//! Filesystem sandbox for agent CLIs (Linux Landlock).
//!
//! An agent CLI that keeps its own shell runs as the user, so without this
//! it could read Remotease's data dir (session token, `secrets.key`, the
//! sealed store, managed SSH keys) and `~/.ssh` directly, going around
//! every Remotease control. Landlock lets an unprivileged process drop
//! filesystem access for itself and everything it spawns, irreversibly,
//! with no root and no user namespaces.
//!
//! Landlock is an allow-list: it can't say "everything except X". So the
//! policy grants the system directories plus, for each denied path, every
//! *sibling* along the way from `$HOME` down to it. Path traversal is not
//! restricted by Landlock, only access, so allowed siblings stay reachable
//! while the denied directory itself is never granted.
//!
//! The launcher is `remotease sandbox-exec --ro P … --rw P … -- PROGRAM
//! ARGS…`: it applies the rules to itself, then `exec`s the agent CLI.
//! Where Landlock is unavailable the shell runs unsandboxed and says so;
//! it never claims a sandbox it doesn't have.

use std::path::{Path, PathBuf};

/// Read + execute everywhere here (system files, toolchains).
const SYSTEM_RO: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/etc",
    "/opt",
    "/snap",
    "/nix",
    "/sys",
    "/proc",
    "/var/lib",
    "/var/cache",
    "/run",
];
/// Read + write (scratch space and devices).
const SYSTEM_RW: &[&str] = &["/tmp", "/var/tmp", "/dev"];

/// Home-relative paths an agent must never read. `.remotease` is the
/// default data dir: denied even when serve runs with `--data-dir`
/// elsewhere, since it may still hold a config with a session token.
pub const HOME_DENY: &[&str] = &[
    ".remotease",
    ".ssh",
    ".gnupg",
    ".local/share/keyrings",
    ".password-store",
];

/// Which paths the agent may read (and execute) or write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    pub read_only: Vec<PathBuf>,
    pub read_write: Vec<PathBuf>,
}

impl Policy {
    /// The sandbox for an operator shell: everything under `home` except
    /// `data_dir` and [`HOME_DENY`], plus the system dirs; `workspace`
    /// (inside the data dir) is read-write and `runtime` (managed CLIs) is
    /// read-only.
    pub fn for_agent(home: &Path, data_dir: &Path, workspace: &Path, runtime: &Path) -> Self {
        let mut deny: Vec<PathBuf> = HOME_DENY.iter().map(|d| home.join(d)).collect();
        deny.push(data_dir.to_path_buf());
        // Every grant goes through the same expansion, so a denied path
        // under a system dir (a `--data-dir` in /var/lib or /tmp, a $HOME
        // under /tmp) is never exposed by that system grant.
        let expand = |roots: &[&str]| -> Vec<PathBuf> {
            roots
                .iter()
                .map(PathBuf::from)
                .filter(|p| p.exists())
                .flat_map(|p| allowed_siblings(&p, &deny))
                .collect()
        };
        let mut read_write = allowed_siblings(home, &deny);
        read_write.extend(expand(SYSTEM_RW));
        // The shell's own workspace (inside the data dir) is the exception.
        read_write.push(workspace.to_path_buf());
        let mut read_only = expand(SYSTEM_RO);
        if runtime.exists() {
            read_only.push(runtime.to_path_buf());
        }
        Self {
            read_only,
            read_write,
        }
    }

    /// `--ro P … --rw P …` for `remotease sandbox-exec`.
    pub fn to_args(&self) -> Vec<String> {
        let mut out = Vec::new();
        for p in &self.read_only {
            out.push("--ro".into());
            out.push(p.to_string_lossy().into_owned());
        }
        for p in &self.read_write {
            out.push("--rw".into());
            out.push(p.to_string_lossy().into_owned());
        }
        out
    }
}

/// Everything directly or indirectly under `root` except `deny` (and their
/// contents), expressed as grantable paths: entries that are neither a
/// denied path nor an ancestor of one are granted whole; ancestors are
/// expanded one level further. Existing entries only: what appears later
/// directly in an expanded directory stays unreachable.
fn allowed_siblings(root: &Path, deny: &[PathBuf]) -> Vec<PathBuf> {
    let relevant: Vec<&PathBuf> = deny.iter().filter(|d| d.starts_with(root)).collect();
    if relevant.is_empty() {
        return vec![root.to_path_buf()];
    }
    if relevant.iter().any(|d| d.as_path() == root) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    names.sort();
    let mut out = Vec::new();
    for entry in names {
        if relevant.iter().any(|d| d.as_path() == entry) {
            continue;
        }
        if relevant.iter().any(|d| d.starts_with(&entry)) && entry.is_dir() {
            out.extend(allowed_siblings(&entry, deny));
        } else {
            out.push(entry);
        }
    }
    out
}

/// Environment variables that hand a process ambient authority over a
/// unix-socket service: the desktop session bus (Secret Service/keyring),
/// ssh-agent and gpg-agent. Landlock before ABI 9 cannot stop `connect()`
/// to a socket path, so the sandboxed agent does not get the addresses.
/// This removes the easy route, not a determined one: a process that
/// guesses `/run/user/<uid>/bus` can still connect (docs/approvals.md).
pub const AMBIENT_AUTHORITY_ENV: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "GNOME_KEYRING_CONTROL",
];

/// True when this kernel can enforce the sandbox.
#[cfg(target_os = "linux")]
pub fn supported() -> bool {
    use landlock::{ABI, Access, AccessFs, Compatible, Ruleset, RulesetAttr};
    Ruleset::default()
        .set_compatibility(landlock::CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V1))
        .and_then(|r| r.create())
        .is_ok()
}

#[cfg(not(target_os = "linux"))]
pub fn supported() -> bool {
    false
}

/// Apply `policy` to the current process (inherited by every child) and
/// replace it with `program`. Only returns on failure; never runs the
/// program unsandboxed.
#[cfg(target_os = "linux")]
pub fn exec(policy: &Policy, program: &str, args: &[String]) -> std::io::Error {
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus,
    };
    use std::os::unix::process::CommandExt;

    let abi = ABI::V1;
    let result = (|| -> Result<RulesetStatus, Box<dyn std::error::Error>> {
        let ro = AccessFs::from_read(abi);
        let rw = AccessFs::from_all(abi);
        let mut ruleset = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(rw)?
            .create()?;
        for p in &policy.read_only {
            if let Ok(fd) = PathFd::new(p) {
                ruleset = ruleset.add_rule(PathBeneath::new(fd, ro))?;
            }
        }
        for p in &policy.read_write {
            if let Ok(fd) = PathFd::new(p) {
                // Files can't take directory-only rights.
                let access = if p.is_dir() {
                    rw
                } else {
                    rw & AccessFs::from_file(abi)
                };
                ruleset = ruleset.add_rule(
                    PathBeneath::new(fd, access).set_compatibility(CompatLevel::BestEffort),
                )?;
            }
        }
        Ok(ruleset.restrict_self()?.ruleset)
    })();
    match result {
        Ok(RulesetStatus::FullyEnforced) => {
            let mut cmd = std::process::Command::new(program);
            cmd.args(args);
            for var in AMBIENT_AUTHORITY_ENV {
                cmd.env_remove(var);
            }
            cmd.exec()
        }
        Ok(other) => std::io::Error::other(format!(
            "sandbox only partly enforced ({other:?}); refusing to start"
        )),
        Err(e) => std::io::Error::other(format!("could not set up the sandbox: {e}")),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn exec(_policy: &Policy, _program: &str, _args: &[String]) -> std::io::Error {
    std::io::Error::other("the agent sandbox needs Linux Landlock")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    }

    #[test]
    fn denied_paths_and_their_parents_are_never_granted_whole() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        for f in [
            ".remotease/config.json",
            ".ssh/id_ed25519",
            ".claude/settings.json",
            ".local/bin/claude",
            ".local/share/keyrings/login.keyring",
            ".local/share/devin/state",
            "projects/app/main.rs",
        ] {
            touch(&h.join(f));
        }
        let data = h.join(".remotease");
        let ws = data.join("operator/01ABC");
        std::fs::create_dir_all(&ws).unwrap();
        let p = Policy::for_agent(h, &data, &ws, &data.join("runtime"));
        let granted: Vec<&PathBuf> = p.read_only.iter().chain(&p.read_write).collect();

        // Agent logins and code stay reachable.
        for ok in [".claude", ".local/bin", ".local/share/devin", "projects"] {
            assert!(
                granted.contains(&&h.join(ok)),
                "{ok} should be granted: {granted:?}"
            );
        }
        // Nothing grants a denied path, a parent of one, or anything inside.
        for denied in [".remotease", ".ssh", ".local/share/keyrings"] {
            let d = h.join(denied);
            for g in &granted {
                let inside_ws = g.starts_with(&ws);
                assert!(
                    inside_ws || (!g.starts_with(&d) && !d.starts_with(g.as_path())),
                    "{} would expose {}",
                    g.display(),
                    d.display()
                );
            }
        }
        // ...except the shell's own workspace, which is read-write.
        assert!(p.read_write.contains(&ws));
        assert!(
            !granted.contains(&&h.to_path_buf()),
            "home itself is never granted whole"
        );
    }

    #[test]
    fn default_data_dir_is_denied_even_with_a_custom_data_dir() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        touch(&h.join(".remotease/config.json"));
        touch(&h.join("work/custom-data/config.json"));
        touch(&h.join("work/notes.txt"));
        let data = h.join("work/custom-data");
        let ws = data.join("operator/01X");
        std::fs::create_dir_all(&ws).unwrap();
        let p = Policy::for_agent(h, &data, &ws, &data.join("runtime"));
        let granted: Vec<&PathBuf> = p.read_only.iter().chain(&p.read_write).collect();
        for d in [h.join(".remotease"), data.clone()] {
            assert!(
                granted
                    .iter()
                    .all(|g| g.starts_with(&ws)
                        || (!g.starts_with(&d) && !d.starts_with(g.as_path()))),
                "{} exposed: {granted:?}",
                d.display()
            );
        }
        assert!(granted.contains(&&h.join("work/notes.txt")));
    }

    #[test]
    fn args_round_trip_the_policy() {
        let p = Policy {
            read_only: vec!["/usr".into()],
            read_write: vec!["/tmp".into()],
        };
        assert_eq!(p.to_args(), ["--ro", "/usr", "--rw", "/tmp"]);
    }
}

//! Remote agent shells: the pieces `ShellManager::open_remote` assembles
//! into a spawned `ssh -tt` under `portable-pty` — the local pty IS the
//! transport (SIGWINCH propagates through OpenSSH to the remote pty, so
//! the existing `PtySession`/WS-bridge/reaper stack works untouched).
//!
//! Everything here builds text or argv only; the manager does the
//! registry invokes and the spawn. The invariants the spawned command
//! line must satisfy:
//!
//! - Discrete argv everywhere — the remote command is one argv element,
//!   never interpolated into a local shell string.
//! - Host-key pin identical to `ssh.forward`: strict checking against
//!   the managed `keys/vps-<id>.known_hosts` file, the user's own
//!   known_hosts ignored — `accept-new` never reaches a spawned ssh.
//! - `BatchMode=yes` — a pty child must never stall on a password
//!   prompt; auth is the managed keyfile or it fails.
//! - `ExitOnForwardFailure=yes` — a lost box-side bind kills the child
//!   rather than leaving a shell whose MCP bridge silently does not
//!   exist.

use std::path::{Path, PathBuf};

use base64::Engine;
use rand::Rng;
use serde_json::json;

use crate::{CliKind, ShellError};

/// Inclusive range the box-side `-R` forward port is drawn from. A
/// random pick in a wide band keeps collisions rare; a failed spawn
/// retries once with a fresh draw.
const FWD_PORT_MIN: u16 = 40000;
const FWD_PORT_MAX: u16 = 60000;

/// Where the bootstrap lands on the box. `$HOME` stays unexpanded in
/// these paths — the remote command double-quotes each one so the box's
/// own shell expands it for the SSH user.
const REMOTE_DIR: &str = "$HOME/.remotease";

/// The shell's own `mcp-<id>.json` — per-shell so two shells on one SSH
/// account never overwrite each other's token/forward URL.
pub(crate) fn remote_mcp_path(shell_id: &str) -> String {
    format!("{REMOTE_DIR}/mcp-{shell_id}.json")
}

/// The shell's own `context-<id>.md` — same per-shell rule as the MCP
/// fragment.
pub(crate) fn remote_context_path(shell_id: &str) -> String {
    format!("{REMOTE_DIR}/context-{shell_id}.md")
}

fn invalid(msg: impl Into<String>) -> ShellError {
    ShellError::InvalidInput(msg.into())
}

/// The box-side forward port for one spawn attempt.
pub(crate) fn pick_forward_port() -> u16 {
    rand::rng().random_range(FWD_PORT_MIN..=FWD_PORT_MAX)
}

/// Everything in the spawned `ssh` argv that comes from platform state.
/// Fields reaching the wire are already validated/canonical (the caller
/// ran [`check_ssh_user`]; `host` is a parsed `IpAddr` display string;
/// both file paths are `sys.*` capability outputs).
pub(crate) struct RemoteSshSpec {
    /// Managed keyfile path (`sys.keyfile.write` output).
    pub keyfile: PathBuf,
    pub user: String,
    pub host: String,
    /// Managed known_hosts pinning the box's host key (`ssh.known_hosts`).
    pub known_hosts: PathBuf,
    /// Port the box's sshd listens on.
    pub ssh_port: u16,
    /// Box-side port the forward binds (`127.0.0.1:fwd_port` on the box).
    pub fwd_port: u16,
    /// Platform API bind the forward reaches back to — the `-R` target's
    /// address family must match it or a `::1` listener is unreachable.
    pub api_bind: std::net::SocketAddr,
    /// The remote command string — passed as one discrete argv element.
    pub remote_command: String,
}

/// The exact argv the remote-shell `ssh` runs (argv[0] included, for
/// parity with `forward_argv`'s contract).
pub(crate) fn remote_ssh_argv(spec: &RemoteSshSpec) -> Vec<String> {
    vec![
        "ssh".to_string(),
        "-tt".to_string(),
        "-i".to_string(),
        spec.keyfile.display().to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "StrictHostKeyChecking=yes".to_string(),
        "-o".to_string(),
        format!("UserKnownHostsFile={}", spec.known_hosts.display()),
        "-o".to_string(),
        "GlobalKnownHostsFile=/dev/null".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=30".to_string(),
        "-R".to_string(),
        format!(
            "127.0.0.1:{}:{}:{}",
            spec.fwd_port,
            ssh_target_host(spec.api_bind.ip()),
            spec.api_bind.port()
        ),
        "-p".to_string(),
        spec.ssh_port.to_string(),
        format!("{}@{}", spec.user, spec.host),
        spec.remote_command.clone(),
    ]
}

/// The `-R` target host: the platform's API bind IP, bracketed for
/// IPv6 (`[::1]`) since ssh parses the forward spec on `:`. A bind on
/// `::1` must not emit a `127.0.0.1` target — the forward would point at
/// a listener that isn't there.
pub(crate) fn ssh_target_host(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
        v4 => v4.to_string(),
    }
}

/// Single-quote `s` for safe interpolation into a POSIX shell command —
/// wraps in `'...'`, escaping any `'` in `s` as `'\''`.
fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// The remote command sshd executes on the box: land in `cwd` (the SSH
/// user's home when absent — a bare `cd`), export the MCP config/context
/// paths, and exec the CLI with its MCP attach args.
///
/// Every interpolated value is single-quoted (`cwd`, which rejects a
/// literal `'` outright) or double-quoted fixed catalog text (the
/// `$HOME`-prefixed paths, the CLI name, and `spawn_args` tokens — each
/// re-checked against [`check_remote_token`] before it enters the
/// command). Nothing caller-controlled reaches the remote shell raw.
///
/// `sudo_user: Some(u)` wraps the whole generated command in
/// `sudo -u <u> -H bash -c '…'` — the fallback path for an OS user with
/// no own SSH credential: the session still logs in as the box's
/// orchestration identity, but the agent CLI itself runs as `u`, with
/// `-H` so `$HOME` (and therefore the MCP config/context paths) resolve
/// to `u`'s home, not the login user's.
pub(crate) fn remote_command(
    cwd: Option<&str>,
    cli: CliKind,
    shell_id: &str,
    sudo_user: Option<&str>,
) -> Result<String, ShellError> {
    let cd = match cwd {
        None | Some("") => "cd".to_string(),
        Some(dir) => {
            if dir.contains('\'') || dir.starts_with('-') {
                return Err(invalid(
                    "cwd contains characters unsafe for a remote command",
                ));
            }
            format!("cd '{dir}'")
        }
    };
    let mcp_path = remote_mcp_path(shell_id);
    let context_path = remote_context_path(shell_id);
    let mut tokens = vec![cli.binary().to_string()];
    tokens.extend(cli.spawn_args(Path::new(&mcp_path)));
    for token in &tokens {
        check_remote_token(token)?;
    }
    let argv: Vec<String> = tokens.iter().map(|t| format!("\"{t}\"")).collect();
    // Fleet-managed install dirs lead PATH so a `clis.install`-managed
    // binary resolves — sshd hands the remote command the stock
    // non-login PATH, which finds none of them. Same prelude order the
    // clis app's own scripts use.
    let cmd = format!(
        "{cd} && env PATH=\"{REMOTE_PATH_PREFIX}:$PATH\" \
         REMOTEASE_MCP_CONFIG=\"{mcp_path}\" \
         REMOTEASE_CONTEXT=\"{context_path}\" {}",
        argv.join(" ")
    );
    match sudo_user {
        None => Ok(cmd),
        Some(user) => {
            if !remotease_inventory::ssh_user_is_safe(user) {
                return Err(invalid(
                    "os_user contains characters unsafe for a remote command",
                ));
            }
            Ok(format!(
                "sudo -u {user} -H bash -c {}",
                shell_single_quote(&cmd)
            ))
        }
    }
}

/// Managed install dirs the remote command prepends to PATH — the
/// managed node toolchain, the managed npm prefix, and the `pip --user`
/// bin dir, matching `remotease-app-clis`' PATH_PRELUDE. $HOME stays
/// unexpanded: the remote shell resolves it inside the double-quoted
/// env assignment.
const REMOTE_PATH_PREFIX: &str =
    "$HOME/.remotease/node/bin:$HOME/.remotease/npm/bin:$HOME/.local/bin";

/// A token in the remote command's argv tail: catalog flags and the
/// `$HOME`-prefixed config path. A `"`, quote, whitespace, or shell
/// metacharacter would break the double-quote wrapping — rejected rather
/// than escaped, because these tokens are generated, never user-supplied.
fn check_remote_token(token: &str) -> Result<(), ShellError> {
    let ok = !token.is_empty()
        && token.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-' | '$' | '=' | '+' | ':')
        });
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "cli arg contains characters unsafe for a remote command: {token:?}"
        )))
    }
}

/// `ssh_user` reaches argv as `user@host` — a discrete argument, but a
/// value beginning with `-` would be consumed as another ssh option
/// (`-oProxyCommand=…` runs a command). The charset itself is shared
/// with `ssh.forward` — one predicate in remotease-inventory, so the
/// allowlist can't drift between two interpolation points.
pub(crate) fn check_ssh_user(user: &str) -> Result<(), ShellError> {
    if remotease_inventory::ssh_user_is_safe(user) {
        Ok(())
    } else {
        Err(invalid(
            "ssh_user contains characters unsafe for a remote command",
        ))
    }
}

/// The `~/.remotease/mcp-<id>.json` written on the box: this shell's
/// session-scoped token behind the loopback forward, in the
/// `mcpServers` client fragment format. It is the only credential that
/// ever crosses to the box — session-scoped, loopback-only, and revoked
/// when the shell closes.
pub(crate) fn remote_mcp_config(fwd_port: u16, token: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "remotease": {
                "type": "http",
                "url": format!("http://127.0.0.1:{fwd_port}/mcp/{token}"),
            }
        }
    }))
    .expect("remote mcp config must serialize")
}

/// The `ssh.exec` payload that writes this shell's `mcp-<id>.json` +
/// `context-<id>.md` on the box. Bodies go over as base64 inside single
/// quotes — the base64 alphabet can never close them. Per-shell paths
/// mean a second shell's bootstrap never rewrites the first's config.
pub(crate) fn bootstrap_command(mcp_config: &str, context: &str, shell_id: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    let mcp_path = remote_mcp_path(shell_id);
    let context_path = remote_context_path(shell_id);
    // `umask 077` before the mkdir: the mcp-<id>.json token is the only
    // credential the box holds, and a default umask would leave it
    // world-readable to every local user for the shell's lifetime.
    format!(
        "umask 077 && mkdir -p \"{REMOTE_DIR}\" && chmod 700 \"{REMOTE_DIR}\" && \
         printf %s '{}' | base64 -d > \"{mcp_path}\" && \
         chmod 600 \"{mcp_path}\" && \
         printf %s '{}' | base64 -d > \"{context_path}\" && \
         chmod 600 \"{context_path}\"",
        b64.encode(mcp_config),
        b64.encode(context),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> RemoteSshSpec {
        RemoteSshSpec {
            keyfile: PathBuf::from("/home/u/.remotease/keys/vps-3"),
            user: "deploy".to_string(),
            host: "203.0.113.10".to_string(),
            known_hosts: PathBuf::from("/home/u/.remotease/keys/vps-3.known_hosts"),
            ssh_port: 2222,
            fwd_port: 49152,
            api_bind: "127.0.0.1:8080".parse().unwrap(),
            remote_command: "cd && env A=1 claude".to_string(),
        }
    }

    #[test]
    fn argv_is_discrete_and_pinned() {
        let argv = remote_ssh_argv(&spec());
        assert_eq!(argv[0], "ssh");
        assert!(argv.contains(&"-tt".to_string()));
        assert!(argv.contains(&"BatchMode=yes".to_string()));
        assert!(argv.contains(&"StrictHostKeyChecking=yes".to_string()));
        assert!(
            argv.contains(
                &"UserKnownHostsFile=/home/u/.remotease/keys/vps-3.known_hosts".to_string()
            )
        );
        assert!(argv.contains(&"GlobalKnownHostsFile=/dev/null".to_string()));
        assert!(argv.contains(&"ExitOnForwardFailure=yes".to_string()));
        assert!(
            argv.contains(&"127.0.0.1:49152:127.0.0.1:8080".to_string()),
            "-R forward: {argv:?}"
        );
        assert_eq!(argv[argv.len() - 2], "deploy@203.0.113.10");
        assert_eq!(argv.last().unwrap(), "cd && env A=1 claude");
        // accept-new or TOFU can never appear in a spawned argv.
        assert!(!argv.iter().any(|a| a.contains("accept-new")));
    }

    #[test]
    fn ipv6_bind_targets_ipv6_loopback() {
        let mut spec = spec();
        spec.api_bind = "[::1]:8080".parse().unwrap();
        let argv = remote_ssh_argv(&spec);
        assert!(
            argv.contains(&"127.0.0.1:49152:[::1]:8080".to_string()),
            "-R forward must target the IPv6 bind: {argv:?}"
        );
    }

    #[test]
    fn remote_command_quotes_interpolated_values() {
        let cmd = remote_command(Some("/srv/app"), CliKind::Claude, "s1", None).unwrap();
        assert!(
            cmd.starts_with("cd '/srv/app' && env "),
            "remote command: {cmd}"
        );
        assert!(cmd.contains("REMOTEASE_MCP_CONFIG=\"$HOME/.remotease/mcp-s1.json\""));
        assert!(cmd.contains("REMOTEASE_CONTEXT=\"$HOME/.remotease/context-s1.md\""));
        assert!(cmd.ends_with("\"claude\" \"--mcp-config\" \"$HOME/.remotease/mcp-s1.json\""));
    }

    #[test]
    fn sudo_user_wraps_the_whole_command_with_h_for_home() {
        let cmd = remote_command(None, CliKind::Sh, "s1", Some("alice")).unwrap();
        assert!(
            cmd.starts_with("sudo -u alice -H bash -c '"),
            "remote command: {cmd}"
        );
        assert!(cmd.contains("cd && env"));
        assert!(cmd.ends_with('\''));
    }

    #[test]
    fn sudo_user_with_unsafe_chars_is_rejected() {
        for bad in ["alice; rm -rf /", "../root", "al'ice"] {
            assert!(
                matches!(
                    remote_command(None, CliKind::Sh, "s1", Some(bad)),
                    Err(ShellError::InvalidInput(_))
                ),
                "sudo_user {bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn remote_shell_paths_are_per_shell() {
        // Two shells on one SSH account must never share their MCP
        // config — a second bootstrap would steal the first's identity.
        assert_ne!(remote_mcp_path("a"), remote_mcp_path("b"));
        let cmd = remote_command(None, CliKind::Sh, "a", None).unwrap();
        assert!(cmd.contains("mcp-a.json"));
        assert!(!cmd.contains("mcp-b.json"));
    }

    #[test]
    fn remote_command_defaults_to_remote_home() {
        let cmd = remote_command(None, CliKind::Sh, "s1", None).unwrap();
        assert!(cmd.starts_with("cd && env "), "remote command: {cmd}");
    }

    #[test]
    fn remote_command_prepends_fleet_install_dirs_to_path() {
        // The remote command must resolve fleet-managed CLIs — sshd's
        // stock PATH finds none of the managed install dirs.
        let cmd = remote_command(None, CliKind::Sh, "s1", None).unwrap();
        assert!(
            cmd.contains(
                "PATH=\"$HOME/.remotease/node/bin:$HOME/.remotease/npm/bin:$HOME/.local/bin:$PATH\""
            ),
            "remote command: {cmd}"
        );
    }

    #[test]
    fn bootstrap_command_locks_down_token_file_permissions() {
        let cmd = bootstrap_command("{}", "ctx", "s1");
        assert!(cmd.starts_with("umask 077"), "bootstrap: {cmd}");
        assert!(cmd.contains("chmod 700"));
        assert!(cmd.contains("chmod 600 \"$HOME/.remotease/mcp-s1.json\""));
        assert!(cmd.contains("chmod 600 \"$HOME/.remotease/context-s1.md\""));
    }

    #[test]
    fn remote_command_rejects_shell_syntax_in_cwd() {
        for bad in ["'$(rm -rf ~)'", "a'b", "--version"] {
            assert!(
                matches!(
                    remote_command(Some(bad), CliKind::Sh, "s1", None),
                    Err(ShellError::InvalidInput(_))
                ),
                "cwd {bad:?} must not reach the remote command"
            );
        }
    }

    #[test]
    fn ssh_user_charset_matches_forward_rule() {
        for ok in ["deploy", "root", "a_b-c.d", "_svc"] {
            assert!(check_ssh_user(ok).is_ok(), "{ok} must be allowed");
        }
        for bad in ["", "-oProxyCommand=x", "a b", "a;b", &"x".repeat(65)] {
            assert!(check_ssh_user(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn forward_port_pick_stays_in_range() {
        for _ in 0..64 {
            let port = pick_forward_port();
            assert!((FWD_PORT_MIN..=FWD_PORT_MAX).contains(&port));
        }
    }
}

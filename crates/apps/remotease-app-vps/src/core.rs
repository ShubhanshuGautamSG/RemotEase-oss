//! The `vps` app's pure core: input validation, probe parsing, the
//! ssh_config fragment, recipe constants, and the capability schemas.
//!
//! Two shells share this module verbatim — the in-tree capabilities
//! (async [`remotease_registry::Capability`] impls that reroute every
//! platform touch through the registry's `ssh.*`/`secrets.*`/
//! `inventory.vps.*`/`sys.*` primitives) and the wasm32-wasip1 guest
//! (`PluginCapability` impls in `src/bin/vps_plugin.rs` driving the same
//! primitives via `cap_call`). Nothing here touches the registry,
//! inventory, secrets, files, or the network, so it compiles cleanly on
//! both targets.

use serde_json::{Value, json};

use remotease_recipes::{Recipe, RenderedStep};

/// The recipe document embedded in both binaries — parsed per call so a
/// corrupt file surfaces as a capability error, never a panic.
pub const UBUNTU_HARDEN_YML: &[u8] = include_bytes!("../recipes/ubuntu-harden.yml");

/// The sudo user the recipe creates and post-harden logins authenticate as.
pub const DEPLOY_USER: &str = "deploy";

/// The recipe step the job itself executes via `ssh.probe` — its `run`
/// is empty in the YAML: nothing executes on the pooled session.
pub const VERIFY_STEP: &str = "verify_new_login";

/// Placeholder pubkey for dry-run rendering — the real keypair is
/// generated inside the real run and never exists during a preview.
pub const DRY_RUN_PUBKEY: &str = "ssh-ed25519 <generated-at-run> remotease";

/// Errors the pure core reports. Each shell maps the variants onto its
/// own error type (`CapabilityError`/`GuestError`) one-to-one, so the
/// wire codes are identical whichever side produced the failure.
#[derive(Debug)]
pub enum CoreError {
    InvalidInput(String),
    NotFound(String),
    Internal(String),
}

impl CoreError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidInput(msg.into())
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
}

/// `(input, output)` JSON schemas per capability — both shells declare
/// the identical wire contract by construction.
pub mod schema {
    use serde_json::{Value, json};

    pub fn import() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "ip": { "type": "string" },
                    "ssh_port": { "type": "integer", "default": 22 },
                    "root_password": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["ip", "root_password"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "vps": { "type": "object" },
                    "probe": { "type": "object" }
                },
                "required": ["vps"]
            }),
        )
    }

    pub fn probe() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "status": { "type": "string" },
                    "host_key_fp": { "type": ["string", "null"] }
                },
                "required": ["vps_id", "status"]
            }),
        )
    }

    pub fn list() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "vps": { "type": "array" } },
                "required": ["vps"]
            }),
        )
    }

    pub fn list_users() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "users": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string" },
                                "home": { "type": "string" }
                            },
                            "required": ["name", "home"]
                        }
                    }
                },
                "required": ["users"]
            }),
        )
    }

    pub fn user_credentials_add() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "os_user": { "type": "string", "pattern": "^[a-z_][a-z0-9_-]{0,31}$" },
                    "kind": { "type": "string", "enum": ["password", "key"] },
                    "value": { "type": "string" },
                    "passphrase": { "type": "string" }
                },
                "required": ["vps_id", "os_user", "kind", "value"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "os_user": { "type": "string" },
                    "kind": { "type": "string" }
                },
                "required": ["os_user", "kind"]
            }),
        )
    }

    pub fn user_credentials_list() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "credentials": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "os_user": { "type": "string" },
                                "kind": { "type": "string" }
                            },
                            "required": ["os_user", "kind"]
                        }
                    }
                },
                "required": ["credentials"]
            }),
        )
    }

    pub fn user_credentials_remove() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "os_user": { "type": "string", "pattern": "^[a-z_][a-z0-9_-]{0,31}$" }
                },
                "required": ["vps_id", "os_user"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        )
    }

    pub fn harden() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "dry_run": { "type": "boolean", "default": false }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        )
    }

    pub fn profile_write() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "alias": { "type": "string" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "host": { "type": "string" },
                    "path": { "type": "string" },
                    "key_path": { "type": ["string", "null"] }
                },
                "required": ["vps_id", "host", "path", "key_path"]
            }),
        )
    }
}

// ── input parsing ───────────────────────────────────────────────────

/// `vps.import`'s validated input.
pub struct ImportInput {
    pub ip: String,
    pub ssh_port: u16,
    /// The raw password — handed to `secrets.put` immediately; never
    /// stored, logged, or returned anywhere.
    pub root_password: String,
    pub name: String,
}

pub fn import_input(input: &Value) -> Result<ImportInput, CoreError> {
    let ip: std::net::IpAddr = input["ip"]
        .as_str()
        .ok_or_else(|| CoreError::invalid("ip must be a string"))?
        .parse()
        .map_err(|_| CoreError::invalid("ip is not a valid address"))?;
    let ssh_port = match input.get("ssh_port") {
        None | Some(Value::Null) => 22,
        Some(v) => v
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| CoreError::invalid("ssh_port out of range"))?,
    };
    let root_password = input["root_password"]
        .as_str()
        .ok_or_else(|| CoreError::invalid("root_password must be a string"))?
        .to_string();
    let name = input["name"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("vps-{ip}"));
    Ok(ImportInput {
        ip: ip.to_string(),
        ssh_port,
        root_password,
        name,
    })
}

pub fn vps_id(input: &Value) -> Result<i64, CoreError> {
    input["vps_id"]
        .as_i64()
        .ok_or_else(|| CoreError::invalid("vps_id must be an integer"))
}

/// `vps.harden`'s validated input.
pub struct HardenInput {
    pub vps_id: i64,
    pub dry_run: bool,
}

pub fn harden_input(input: &Value) -> Result<HardenInput, CoreError> {
    Ok(HardenInput {
        vps_id: vps_id(input)?,
        dry_run: input["dry_run"].as_bool().unwrap_or(false),
    })
}

/// `vps.profile.write`'s validated input.
pub struct ProfileInput {
    pub vps_id: i64,
    pub alias: Option<String>,
}

pub fn profile_input(input: &Value) -> Result<ProfileInput, CoreError> {
    Ok(ProfileInput {
        vps_id: vps_id(input)?,
        alias: input["alias"].as_str().map(str::to_string),
    })
}

// ── probe ───────────────────────────────────────────────────────────

/// Facts gathered from a live box over SSH. `uname` is the reachability
/// check — it must succeed. Distro id and listening ports are
/// best-effort extras for display; a box without `ss`/`/etc/os-release`
/// still probes fine.
pub struct ProbeReport {
    pub uname: String,
    pub distro_id: Option<String>,
    pub listening_ports: Vec<String>,
}

impl ProbeReport {
    pub fn to_json(&self) -> Value {
        json!({
            "uname": self.uname,
            "distro_id": self.distro_id,
            "listening_ports": self.listening_ports,
        })
    }
}

/// The required reachability check: the `ssh.exec` reply for
/// `uname -sm`. A non-zero exit is the probe's failure.
pub fn uname_from_exec(out: &Value) -> Result<String, CoreError> {
    let exit = out["exit_code"].as_i64().unwrap_or(-1);
    if exit != 0 {
        return Err(CoreError::internal(format!(
            "probe failed (exit {exit}): {}",
            out["stderr"].as_str().unwrap_or("").trim()
        )));
    }
    Ok(out["stdout"].as_str().unwrap_or("").trim().to_string())
}

/// Successful-exec `stdout`, or `None` — for the best-effort probes,
/// which never carry the reachability signal.
fn stdout_if_ok(out: Option<&Value>) -> Option<&str> {
    let out = out?;
    (out["exit_code"].as_i64() == Some(0))
        .then(|| out["stdout"].as_str())
        .flatten()
}

/// Assemble the report from the three `ssh.exec` replies.
pub fn probe_report(uname: String, os_release: Option<&Value>, ss: Option<&Value>) -> ProbeReport {
    ProbeReport {
        uname,
        distro_id: stdout_if_ok(os_release).and_then(parse_os_release_id),
        listening_ports: stdout_if_ok(ss).map(parse_listen_ports).unwrap_or_default(),
    }
}

/// `ID=` line of `/etc/os-release` (e.g. `ubuntu`, `debian`).
pub fn parse_os_release_id(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        l.strip_prefix("ID=")
            .map(|v| v.trim_matches('"').to_string())
    })
}

/// Local `address:port` column of `ss -tln` output, one per LISTEN line.
pub fn parse_listen_ports(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut cols = l.split_whitespace();
            if cols.next()? == "LISTEN" {
                cols.nth(2).map(str::to_string)
            } else {
                None
            }
        })
        .collect()
}

// ── profile ─────────────────────────────────────────────────────────

/// Upper bound on the derived alias — it becomes a filename and a `Host`
/// token, so arbitrary length is not welcome.
const MAX_ALIAS_LEN: usize = 64;

/// `remotease-<base>` with `base` mapped onto `[A-Za-z0-9._-]` (every
/// other byte becomes `-`, `/` included — the alias can never climb out
/// of `config.d`). Bounded to [`MAX_ALIAS_LEN`]; an empty result is
/// invalid.
pub fn host_alias(base: &str) -> Result<String, CoreError> {
    let mut safe: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(MAX_ALIAS_LEN)
        .collect();
    while safe.ends_with('.') || safe.ends_with('-') {
        safe.pop();
    }
    if safe.is_empty() {
        return Err(CoreError::invalid("name/alias yields no usable host alias"));
    }
    Ok(format!("remotease-{safe}"))
}

/// The exact fragment text `vps.profile.write` persists — the golden
/// file `tests/fixtures/profile.conf` pins this byte-for-byte.
pub fn fragment_body(host: &str, ip: &str, user: &str, port: u16, has_key: bool) -> String {
    let mut body = format!(
        "# Remotease managed profile — regenerate with `vps.profile.write`.\n\
         Host {host}\n    HostName {ip}\n    User {user}\n    Port {port}\n"
    );
    if has_key {
        body.push_str(&format!(
            "    IdentityFile ~/.remotease/keys/{host}\n    IdentitiesOnly yes\n"
        ));
    }
    body
}

// ── harden ──────────────────────────────────────────────────────────

/// Parse the embedded recipe. `Recipe::load` failure is internal: the
/// document is compile-time data for both shells.
pub fn ubuntu_harden_recipe() -> Result<Recipe, CoreError> {
    Recipe::load(UBUNTU_HARDEN_YML)
        .map_err(|e| CoreError::internal(format!("embedded recipe unreadable: {e}")))
}

/// The recipe's `destructive` step names — the approval gates (`lockout`
/// for the shipped recipe).
pub fn gated_steps(recipe: &Recipe) -> Vec<String> {
    recipe
        .steps
        .iter()
        .filter(|s| s.destructive)
        .map(|s| s.name.clone())
        .collect()
}

/// Rendered steps as the dry-run output's `steps` array.
pub fn steps_json(steps: &[RenderedStep]) -> Value {
    Value::Array(
        steps
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "check": s.check,
                    "run": s.run,
                    "verify": s.verify,
                    "destructive": s.destructive,
                })
            })
            .collect(),
    )
}

/// A real login user discovered on a managed box, from `getent passwd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswdUser {
    pub name: String,
    pub home: String,
}

/// Shells `getent passwd` output never represents a real interactive login.
const NOLOGIN_SHELLS: &[&str] = &["/usr/sbin/nologin", "/bin/false", "/sbin/nologin"];

/// Parse `getent passwd` lines (`name:x:uid:gid:gecos:home:shell`) into real
/// login users: `uid == 0` (root) or `uid >= 1000`, excluding nologin/false
/// shells. Sorted with `ssh_user` first, then alphabetically by name.
pub fn parse_passwd(raw: &str, ssh_user: &str) -> Vec<PasswdUser> {
    let mut users: Vec<PasswdUser> = raw
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.splitn(7, ':').collect();
            if fields.len() < 7 {
                return None;
            }
            let name = fields[0];
            let uid: u32 = fields[2].parse().ok()?;
            let home = fields[5];
            let shell = fields[6];
            if (uid == 0 || uid >= 1000) && !NOLOGIN_SHELLS.contains(&shell) {
                Some(PasswdUser {
                    name: name.to_string(),
                    home: home.to_string(),
                })
            } else {
                None
            }
        })
        .collect();
    users.sort_by(|a, b| {
        let a_first = a.name == ssh_user;
        let b_first = b.name == ssh_user;
        match (a_first, b_first) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.cmp(&b.name),
        }
    });
    users
}

/// Bounded stderr for failure messages — a remote box could echo back an
/// arbitrarily large blob, and the message lands in the `failed` row.
/// Keeps the *tail*: a failed command's actionable reason (the real
/// `npm error ...` line, a permission denial, etc.) is almost always
/// the last thing printed — npm, for one, always writes a "new major
/// version available" notice before any real error, so clipping the
/// head would show only that noise.
pub fn clip(s: &str) -> String {
    let trimmed = s.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let start = chars.len().saturating_sub(256);
    chars[start..].iter().collect()
}

#[cfg(test)]
mod clip_tests {
    use super::clip;

    #[test]
    fn keeps_the_tail_not_the_head() {
        let noise = "notice noise ".repeat(30);
        let marker = "npm error: the real reason";
        let input = format!("{noise}{marker}");
        assert!(input.chars().count() > 256);
        let out = clip(&input);
        assert!(
            out.ends_with(marker),
            "expected tail to end with the real error, got: {out}"
        );
        assert!(
            !out.starts_with("notice noise"),
            "expected the noise prefix to be clipped away, got: {out}"
        );
    }

    #[test]
    fn multibyte_boundary_does_not_panic() {
        let stderr = format!("{}a", "é".repeat(300));
        let out = clip(&stderr);
        assert!(out.ends_with('a'));
        assert_eq!(out.chars().count(), 256);
    }
}

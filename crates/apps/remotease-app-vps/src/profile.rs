//! `vps.profile.write` — emit an Include-ready `ssh_config` fragment at
//! `~/.ssh/config.d/remotease-<name>` so the user's own `ssh` and VS Code
//! Remote-SSH work unchanged (spec §7.1).
//!
//! When the row authenticates with a key, the private key is materialized
//! under `~/.remotease/keys/` at write time — the one sanctioned place key
//! files exist, always mode `0o600`. The fragment file is `0o600` and the
//! directories it creates are `0o700`.
//!
//! The host alias (`remotease-<name>`) doubles as a file name and an ssh
//! `Host` token, so it is sanitized to `[A-Za-z0-9._-]` before use — a
//! hostile inventory name can never escape `config.d` or inject a second
//! `Host` line.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use remotease_inventory::{InventoryError, Vps};
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

/// Upper bound on the derived alias — it becomes a filename and a `Host`
/// token, so arbitrary length is not welcome.
const MAX_ALIAS_LEN: usize = 64;

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

/// `vps.profile.write{vps_id, alias?}` — write the ssh_config fragment and
/// materialize the key file when the row has a `key_ref`.
///
/// `home` overrides `dirs::home_dir()`; production registration uses
/// [`ProfileWriteCapability::new`], tests use
/// [`ProfileWriteCapability::with_home`].
pub struct ProfileWriteCapability {
    home: Option<PathBuf>,
}

impl ProfileWriteCapability {
    /// Resolve the invoking user's home via `dirs::home_dir()` at call time.
    pub fn new() -> Self {
        Self { home: None }
    }

    /// Write under `home` instead of the real home directory.
    pub fn with_home(home: PathBuf) -> Self {
        Self { home: Some(home) }
    }
}

impl Default for ProfileWriteCapability {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Capability for ProfileWriteCapability {
    fn name(&self) -> &'static str {
        "vps.profile.write"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "alias": { "type": "string" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "host": { "type": "string" },
                    "path": { "type": "string" },
                    "key_path": { "type": ["string", "null"] }
                },
                "required": ["vps_id", "host", "path", "key_path"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: false,
            human_only: false,
            long_running: false,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = input["vps_id"].as_i64().ok_or_else(|| {
            CapabilityError::InvalidInput("vps_id must be an integer".to_string())
        })?;
        let vps = ctx.inventory.get_vps(vps_id).await.map_err(|e| match e {
            InventoryError::NotFound(_) => CapabilityError::NotFound(format!("vps {vps_id}")),
            other => internal(other.to_string()),
        })?;

        let host = host_alias(input["alias"].as_str().unwrap_or(&vps.name))?;
        let home = self
            .home
            .clone()
            .or_else(dirs::home_dir)
            .ok_or_else(|| internal("cannot determine home directory"))?;

        // Resolve the key ref to material — in-memory only until the file
        // write below. This crate is one of the two `resolver` consumers.
        let key = match &vps.key_ref {
            Some(r) => Some(
                ctx.secrets
                    .resolve(r)
                    .map_err(|e| internal(format!("could not resolve {r}: {e}")))?,
            ),
            None => None,
        };

        let written = tokio::task::spawn_blocking(move || write_profile(&home, &host, &vps, key))
            .await
            .map_err(|e| internal(format!("profile write panicked: {e}")))??;

        Ok(json!({
            "vps_id": vps_id,
            "host": written.host,
            "path": written.path.display().to_string(),
            "key_path": written.key_path.map(|p| p.display().to_string()),
        }))
    }
}

/// `remotease-<base>` with `base` mapped onto `[A-Za-z0-9._-]` (every other
/// byte becomes `-`, `/` included — the alias can never climb out of
/// `config.d`). Bounded to [`MAX_ALIAS_LEN`]; an empty result is invalid.
fn host_alias(base: &str) -> Result<String, CapabilityError> {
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
        return Err(CapabilityError::InvalidInput(
            "name/alias yields no usable host alias".to_string(),
        ));
    }
    Ok(format!("remotease-{safe}"))
}

struct Written {
    host: String,
    path: PathBuf,
    key_path: Option<PathBuf>,
}

/// All filesystem effects of the capability in one blocking call: create
/// `~/.ssh/config.d` and `~/.remotease/keys` (new dirs `0o700`), write the
/// key file (`0o600`) when present, then the fragment (`0o600`).
fn write_profile(
    home: &Path,
    host: &str,
    vps: &Vps,
    key: Option<zeroize::Zeroizing<Vec<u8>>>,
) -> Result<Written, CapabilityError> {
    let conf_dir = home.join(".ssh").join("config.d");
    create_dir_private(&conf_dir).map_err(|e| internal(format!("mkdir {conf_dir:?}: {e}")))?;

    let mut body = format!(
        "# Remotease managed profile — regenerate with `vps.profile.write`.\n\
         Host {host}\n    HostName {}\n    User {}\n    Port {}\n",
        vps.ip, vps.ssh_user, vps.ssh_port
    );

    let mut key_path = None;
    if let Some(material) = key {
        let keys_dir = home.join(".remotease").join("keys");
        create_dir_private(&keys_dir).map_err(|e| internal(format!("mkdir {keys_dir:?}: {e}")))?;
        let kp = keys_dir.join(host);
        write_private(&kp, &material).map_err(|e| internal(format!("write {kp:?}: {e}")))?;
        body.push_str(&format!(
            "    IdentityFile ~/.remotease/keys/{host}\n    IdentitiesOnly yes\n"
        ));
        key_path = Some(kp);
    }

    let path = conf_dir.join(host);
    write_private(&path, body.as_bytes()).map_err(|e| internal(format!("write {path:?}: {e}")))?;

    Ok(Written {
        host: host.to_string(),
        path,
        key_path,
    })
}

#[cfg(unix)]
fn create_dir_private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn create_dir_private(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    // `mode` above applies only on create; tighten a pre-existing loose
    // file (a stale 0o644 fragment or key must end up owner-only).
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ProfileWriteCapability>();
};

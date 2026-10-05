//! `ssh.known_hosts` — materialize a box's pinned host key into the managed
//! `keys/vps-<id>.known_hosts` file that spawned `ssh` processes pin against
//! (`UserKnownHostsFile` + `StrictHostKeyChecking=yes`).
//!
//! [`materialize_known_hosts`] is the single probe→pin→write path: it was
//! extracted from `SshForwardCapability::call` so `ssh.forward` and remote
//! agent shells (which `ssh -tt` under a managed pty) produce the byte-
//! identical file — one code path, no dup, never TOFU. Rows predating
//! host-key capture get theirs verified and backfilled by one real
//! connection (the pin check runs on it); a box whose pin cannot be
//! established fails rather than writing a file a spawned `ssh` would
//! reject — or worse, accept.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use remotease_inventory::InventoryError;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use remotease_ssh::SshPool;
use serde_json::{Value, json};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn invalid(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::InvalidInput(msg.into())
}

/// Write `keys/vps-<id>.known_hosts` (mode `0600`, managed dir) holding
/// the box's pinned host key in OpenSSH form, returning the absolute path.
/// When the inventory row lacks a pin, one `verify_probe` connection
/// establishes and backfills it first; the pin is then read back from
/// inventory so the file always carries what the pool verified — never a
/// value supplied by the caller.
pub async fn materialize_known_hosts(
    ctx: &CallCtx,
    vps_id: i64,
) -> Result<PathBuf, CapabilityError> {
    let vps = ctx.inventory.get_vps(vps_id).await.map_err(|e| match e {
        InventoryError::NotFound(_) => CapabilityError::NotFound(format!("vps {vps_id}")),
        other => internal(other.to_string()),
    })?;
    let vps = if vps.host_key.is_none() {
        SshPool::new(Arc::clone(&ctx.secrets), ctx.inventory.clone())
            .verify_probe(vps_id)
            .await
            .map_err(|e| {
                CapabilityError::Internal(format!("host key not pinned and probe failed: {e}"))
            })?;
        ctx.inventory.get_vps(vps_id).await.map_err(|e| match e {
            InventoryError::NotFound(_) => CapabilityError::NotFound(format!("vps {vps_id}")),
            other => internal(other.to_string()),
        })?
    } else {
        vps
    };
    let host_key = vps
        .host_key
        .clone()
        .ok_or_else(|| invalid("box has no pinned host key — run ssh.probe first"))?;

    // The managed known_hosts line: `host algo base64`, bracketed
    // `[host]:port` for non-default ports (OpenSSH's own format).
    let authority = if vps.ssh_port == 22 {
        vps.ip.to_string()
    } else {
        format!("[{}]:{}", vps.ip, vps.ssh_port)
    };
    let kh_line = format!("{authority} {host_key}\n");
    let written = ctx
        .registry
        .invoke_nested(
            ctx,
            "sys.managed_file.write",
            json!({
                "path": format!("keys/vps-{vps_id}.known_hosts"),
                "content_b64": base64::engine::general_purpose::STANDARD.encode(kh_line),
                "mode": "0600",
            }),
        )
        .await?;
    Ok(PathBuf::from(written["path"].as_str().ok_or_else(
        || internal("sys.managed_file.write reply missing path"),
    )?))
}

fn vps_id(input: &Value) -> Result<i64, CapabilityError> {
    let id = input["vps_id"]
        .as_i64()
        .ok_or_else(|| invalid("vps_id must be an integer"))?;
    if id <= 0 {
        return Err(invalid("vps_id must be positive"));
    }
    Ok(id)
}

/// `ssh.known_hosts{vps_id} → {path}` — the registry surface of
/// [`materialize_known_hosts`] for callers that only hold a `Registry`
/// (e.g. `remotease-shell` opening a remote agent shell). Not destructive
/// (writes only the managed file, mutates nothing remote) and instant —
/// no job gating.
pub struct SshKnownHostsCapability;

#[async_trait]
impl Capability for SshKnownHostsCapability {
    fn name(&self) -> &'static str {
        "ssh.known_hosts"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path of the managed known_hosts file pinning this box"
                    }
                },
                "required": ["path"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = vps_id(&input)?;
        let path = materialize_known_hosts(ctx, vps_id).await?;
        Ok(json!({ "path": path.display().to_string() }))
    }
}

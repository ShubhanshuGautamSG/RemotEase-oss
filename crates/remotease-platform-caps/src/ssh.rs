//! `ssh.exec` / `ssh.probe` — the registry-facing wrappers over [`SshPool`]
//! that plugins and apps call instead of holding an `SshPool` themselves.
//! A fresh pool per invocation keeps connection state scoped to the call
//! (the per-invocation pattern from `vps.import`).

use std::sync::Arc;

use async_trait::async_trait;
use remotease_inventory::InventoryError;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use remotease_ssh::{SshError, SshPool};
use serde_json::{Value, json};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn vps_id(input: &Value) -> Result<i64, CapabilityError> {
    input["vps_id"]
        .as_i64()
        .ok_or_else(|| CapabilityError::InvalidInput("vps_id must be an integer".to_string()))
}

fn ssh_err(vps_id: i64, e: SshError) -> CapabilityError {
    match e {
        SshError::Inventory(InventoryError::NotFound(_)) => {
            CapabilityError::NotFound(format!("vps {vps_id}"))
        }
        other => internal(other.to_string()),
    }
}

/// `ssh.exec{vps_id, cmd, user? | stdin?} → {exit_code, stdout, stderr}` — run `cmd` on a
/// managed box over the inventory row's stored credentials and host-key pin.
pub struct SshExecCapability;

#[async_trait]
impl Capability for SshExecCapability {
    fn name(&self) -> &str {
        "ssh.exec"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "cmd": { "type": "string" },
                    "stdin": {
                        "type": "string",
                        "description": "Written to the command's stdin. Use for credentials, which must not be on the command line. Not combinable with `user`."
                    },
                    "user": {
                        "type": "string",
                        "pattern": "^[a-z_][a-z0-9_-]{0,31}$"
                    }
                },
                "required": ["vps_id", "cmd"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "exit_code": { "type": "integer" },
                    "stdout": { "type": "string" },
                    "stderr": { "type": "string" }
                },
                "required": ["exit_code", "stdout", "stderr"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = vps_id(&input)?;
        let cmd = input["cmd"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("cmd must be a string".to_string()))?;
        let user = input["user"].as_str();
        let pool = SshPool::new(Arc::clone(&ctx.secrets), ctx.inventory.clone());
        let out = match (user, input["stdin"].as_str()) {
            (Some(_), Some(_)) => {
                return Err(CapabilityError::InvalidInput(
                    "`stdin` cannot be combined with `user`".to_string(),
                ));
            }
            (Some(os_user), None) => pool.exec_as(vps_id, os_user, cmd).await,
            (None, Some(stdin)) => pool.exec_with_stdin(vps_id, cmd, stdin.as_bytes()).await,
            (None, None) => pool.exec(vps_id, cmd).await,
        }
        .map_err(|e| ssh_err(vps_id, e))?;
        Ok(json!({
            "exit_code": out.exit,
            "stdout": out.stdout,
            "stderr": out.stderr,
        }))
    }
}

/// `ssh.probe{vps_id} → {reachable, host_key_fp?, uname?, error?}` — prove a
/// box answers on a fresh connection (`SshPool::verify_probe`), reporting
/// the pinned host key and a best-effort `uname`. A host-key change is a
/// hard error (the pin invariant), never `reachable: false`.
pub struct SshProbeCapability;

#[async_trait]
impl Capability for SshProbeCapability {
    fn name(&self) -> &str {
        "ssh.probe"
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
                    "reachable": { "type": "boolean" },
                    "host_key_fp": { "type": ["string", "null"] },
                    "uname": { "type": ["string", "null"] },
                    "error": { "type": "string" }
                },
                "required": ["reachable"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = vps_id(&input)?;
        // Fail fast on an unknown row so a missing box is `not_found`, not
        // `reachable: false`.
        ctx.inventory.get_vps(vps_id).await.map_err(|e| match e {
            InventoryError::NotFound(_) => CapabilityError::NotFound(format!("vps {vps_id}")),
            other => internal(other.to_string()),
        })?;

        let pool = SshPool::new(Arc::clone(&ctx.secrets), ctx.inventory.clone());
        match pool.verify_probe(vps_id).await {
            Ok(()) => {
                let uname = pool
                    .exec(vps_id, "uname -sm")
                    .await
                    .ok()
                    .and_then(|o| (o.exit == 0).then(|| o.stdout.trim().to_string()));
                let host_key_fp = ctx
                    .inventory
                    .get_vps(vps_id)
                    .await
                    .map_err(|e| internal(e.to_string()))?
                    .host_key_fp;
                Ok(json!({
                    "reachable": true,
                    "host_key_fp": host_key_fp,
                    "uname": uname,
                }))
            }
            // MITM must surface as an error, never as "unreachable".
            Err(e @ SshError::HostKeyChanged { .. }) => Err(internal(e.to_string())),
            Err(e) => Ok(json!({
                "reachable": false,
                "host_key_fp": null,
                "uname": null,
                "error": e.to_string(),
            })),
        }
    }
}

//! `vps.profile.write` — emit an Include-ready `ssh_config` fragment at
//! `~/.ssh/config.d/remotease-<name>` so the user's own `ssh` and VS Code
//! Remote-SSH work unchanged (spec §7.1).
//!
//! The writes go through the `sys.*` primitives — `sys.managed_file.write`
//! for the fragment, `sys.keyfile.write` for the materialized private key —
//! the only filesystem door the platform exposes (confined to
//! `~/.ssh/config.d/` and `~/.remotease/keys/`, mode `0o600`). Key material
//! never passes through this capability: `sys.keyfile.write` resolves the
//! ref host-side.
//!
//! The host alias (`remotease-<name>`) doubles as a file name and an ssh
//! `Host` token, so it is sanitized to `[A-Za-z0-9._-]` before use — a
//! hostile inventory name can never escape `config.d` or inject a second
//! `Host` line.

use async_trait::async_trait;
use base64::Engine;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core::{self, CoreError};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

/// Map the shared core's errors onto this shell's error type — variants
/// line up one-to-one so the wire code matches the guest's.
fn cerr(e: CoreError) -> CapabilityError {
    match e {
        CoreError::InvalidInput(m) => CapabilityError::InvalidInput(m),
        CoreError::NotFound(m) => CapabilityError::NotFound(m),
        CoreError::Internal(m) => CapabilityError::Internal(m),
    }
}

/// `vps.profile.write{vps_id, alias?}` — write the ssh_config fragment and
/// materialize the key file when the row has a `key_ref`.
pub struct ProfileWriteCapability;

impl ProfileWriteCapability {
    pub fn new() -> Self {
        Self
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
        let (input, output) = core::schema::profile_write();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: false,
            human_only: false,
            long_running: false,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let parsed = core::profile_input(&input).map_err(cerr)?;
        let vps = ctx
            .registry
            .invoke(
                ctx.actor.clone(),
                "inventory.vps.get",
                json!({ "id": parsed.vps_id }),
            )
            .await?;

        let row_str = |key: &str| -> Result<&str, CapabilityError> {
            vps[key]
                .as_str()
                .ok_or_else(|| internal(format!("inventory.vps.get reply missing {key}")))
        };
        let host =
            core::host_alias(parsed.alias.as_deref().unwrap_or(row_str("name")?)).map_err(cerr)?;
        let key_ref = vps["key_ref"].as_str();
        let body = core::fragment_body(
            &host,
            row_str("ip")?,
            row_str("ssh_user")?,
            u16::try_from(vps["ssh_port"].as_u64().unwrap_or(0))
                .map_err(|_| internal("inventory.vps.get reply: bad ssh_port"))?,
            key_ref.is_some(),
        );

        // Key file first, then the fragment — same ordering the direct
        // writer used: a mid-failure leaves materialized key material
        // without a dangling profile, never the reverse.
        let key_path = match key_ref {
            Some(r) => {
                let written = ctx
                    .registry
                    .invoke(
                        ctx.actor.clone(),
                        "sys.keyfile.write",
                        json!({ "secret_ref": r, "name": host }),
                    )
                    .await?;
                Some(
                    written["path"]
                        .as_str()
                        .ok_or_else(|| internal("sys.keyfile.write reply missing path"))?
                        .to_string(),
                )
            }
            None => None,
        };

        let written = ctx
            .registry
            .invoke(
                ctx.actor.clone(),
                "sys.managed_file.write",
                json!({
                    "path": format!(".ssh/config.d/{host}"),
                    "content_b64": base64::engine::general_purpose::STANDARD
                        .encode(body.as_bytes()),
                    "mode": "0600",
                }),
            )
            .await?;
        let path = written["path"]
            .as_str()
            .ok_or_else(|| internal("sys.managed_file.write reply missing path"))?
            .to_string();

        Ok(json!({
            "vps_id": parsed.vps_id,
            "host": host,
            "path": path,
            "key_path": key_path,
        }))
    }
}

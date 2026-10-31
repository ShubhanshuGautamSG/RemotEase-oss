//! `util.gh_runner.status{vps_id, name}` — report whether a runner is
//! installed and, if so, its best-effort live service state and recent log
//! tail. Not a job: an instant read, same shape as `vps.probe`'s best-effort
//! extras. A box with no matching record reports `installed: false`, never
//! an error — "nothing is installed here" is a normal answer, not a fault.

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core::{self, GhRunnerRecord};

async fn cap(ctx: &CallCtx, name: &str, input: Value) -> Result<Value, CapabilityError> {
    ctx.registry.invoke_nested(ctx, name, input).await
}

pub struct StatusCapability;

#[async_trait]
impl Capability for StatusCapability {
    fn name(&self) -> &str {
        "util.gh_runner.status"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "name": { "type": "string" }
                },
                "required": ["vps_id", "name"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "installed": { "type": "boolean" },
                    "service_state": { "type": ["string", "null"] },
                    "log_tail": { "type": ["string", "null"] },
                    "record": { "type": ["object", "null"] }
                },
                "required": ["installed"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = input["vps_id"]
            .as_i64()
            .ok_or_else(|| CapabilityError::InvalidInput("vps_id must be an integer".into()))?;
        let name = input["name"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("name must be a string".into()))?;

        let record: Option<GhRunnerRecord> = ctx
            .inventory
            .kv(core::KV_SCOPE)
            .get(&core::kv_key(vps_id, name))
            .await
            .map_err(|e| CapabilityError::Internal(format!("reading runner record: {e}")))?;

        let Some(record) = record else {
            return Ok(json!({
                "installed": false,
                "service_state": null,
                "log_tail": null,
                "record": null,
            }));
        };

        // The record is read back from app_kv, not re-derived, so a
        // tampered/corrupted `service_name` must be rejected before it
        // reaches a shell command — without discarding or mutating the
        // record itself (the separately gated `remove` flow still needs it
        // untouched).
        if !core::is_valid_service_unit_name(&record.service_name) {
            return Err(CapabilityError::InvalidInput(format!(
                "stored service_name {:?} is not a valid systemd unit name",
                record.service_name
            )));
        }
        let quoted_service_name = remotease_recipes::shq(&record.service_name);

        let service_state = cap(
            ctx,
            "ssh.exec",
            json!({ "vps_id": vps_id, "cmd": format!("systemctl is-active {quoted_service_name}") }),
        )
        .await
        .ok()
        .and_then(|o| o["stdout"].as_str().map(|s| s.trim().to_string()));

        let log_tail = cap(
            ctx,
            "ssh.exec",
            json!({ "vps_id": vps_id, "cmd": format!("journalctl -u {quoted_service_name} -n 50 --no-pager") }),
        )
        .await
        .ok()
        .and_then(|o| o["stdout"].as_str().map(str::to_string));

        Ok(json!({
            "installed": true,
            "service_state": service_state,
            "log_tail": log_tail,
            "record": record,
        }))
    }
}

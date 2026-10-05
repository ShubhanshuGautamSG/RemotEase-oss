//! `vps.list` — the inventory listing behind the UI's Inventory view and
//! any agent's "what boxes do I manage" call. Rows carry refs and display
//! fields only; secret material never appears (same shape `vps.import`
//! returns).

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::import::vps_json;

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

/// `vps.list{}` — every inventory row, oldest first.
pub struct ListCapability;

#[async_trait]
impl Capability for ListCapability {
    fn name(&self) -> &'static str {
        "vps.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "vps": { "type": "array" } },
                "required": ["vps"]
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

    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let rows = ctx
            .inventory
            .list_vps()
            .await
            .map_err(|e| internal(e.to_string()))?;
        Ok(json!({ "vps": rows.iter().map(vps_json).collect::<Vec<_>>() }))
    }
}

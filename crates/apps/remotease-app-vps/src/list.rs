//! `vps.list` — the inventory listing behind the UI's Inventory view and
//! any agent's "what boxes do I manage" call. Rows carry refs and display
//! fields only; secret material never appears (same shape `vps.import`
//! returns).

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core;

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
        let (input, output) = core::schema::list();
        CapabilitySchema { input, output }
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
            .registry
            .invoke(ctx.actor.clone(), "inventory.vps.list", json!({}))
            .await?;
        if !rows.is_array() {
            return Err(internal("inventory.vps.list reply was not an array"));
        }
        Ok(json!({ "vps": rows }))
    }
}

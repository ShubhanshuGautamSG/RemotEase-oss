//! `localvm.cleanup{name}` — delete a stopped VM's record and state
//! dir. Unlike `localvm.destroy` this never powers anything off and
//! isn't a job: it only runs once `probe_state` already says
//! `stopped`, so there's no destructive side effect left to gate
//! behind human approval.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core;
use crate::host::{Host, cerr};

pub struct CleanupCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for CleanupCapability {
    fn name(&self) -> &'static str {
        "localvm.cleanup"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let name = input["name"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("name is required".into()))?
            .to_string();
        if !core::valid_name(&name) {
            return Err(CapabilityError::InvalidInput(format!(
                "invalid VM name {name:?}"
            )));
        }
        self.host.load_record(ctx, &name).await.map_err(cerr)?;
        let state = self.host.probe_state(&name).await;
        if state != "stopped" {
            return Err(CapabilityError::InvalidInput(format!(
                "VM {name:?} is {state} — stop it before cleaning up"
            )));
        }
        let dir = self.host.vm_dir(&name);
        if dir.exists() {
            tokio::fs::remove_dir_all(&dir).await.map_err(|e| {
                cerr(core::CoreError::internal(format!(
                    "remove {}: {e}",
                    dir.display()
                )))
            })?;
        }
        self.host.delete_record(ctx, &name).await.map_err(cerr)?;
        Ok(json!({ "name": name, "cleaned_up": true }))
    }
}

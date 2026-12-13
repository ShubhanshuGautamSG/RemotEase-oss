//! `localvm.discover` — local QEMU and VMware Fusion processes that
//! RemotEase didn't launch. Read-only, no job: this only looks, it never
//! adopts anything on its own.
//!
//! `localvm.adopt` — start tracking a discovered process as an
//! [`crate::core::VmOrigin::Adopted`] [`crate::core::VmRecord`]. Also
//! not a job: nothing is launched or changed on the host, only
//! RemotEase's own bookkeeping.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core;
use crate::host::Host;

pub struct DiscoverCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for DiscoverCapability {
    fn name(&self) -> &'static str {
        "localvm.discover"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({ "type": "object", "additionalProperties": false }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let found = self.host.discover_unmanaged(ctx).await;
        let unmanaged: Vec<Value> = found
            .into_iter()
            .map(|d| {
                json!({
                    "pid": d.pid,
                    "hypervisor": d.hypervisor.as_str(),
                    "name": d.name,
                    "cpus": d.cpus,
                    "memory_mb": d.memory_mb,
                    "disk_path": d.disk_path.map(|p| p.display().to_string()),
                    "ssh_port": d.ssh_port,
                })
            })
            .collect();
        Ok(json!({ "unmanaged": unmanaged }))
    }
}

pub struct AdoptCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for AdoptCapability {
    fn name(&self) -> &'static str {
        "localvm.adopt"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "pid": { "type": "integer" },
                    "name": { "type": "string" }
                },
                "required": ["pid", "name"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let pid = input["pid"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| {
                CapabilityError::InvalidInput("pid must be a positive integer".into())
            })?;
        let name = input["name"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("name is required".into()))?
            .to_string();
        if !core::valid_name(&name) {
            return Err(CapabilityError::InvalidInput(format!(
                "invalid name {name:?}"
            )));
        }
        if self.host.load_record(ctx, &name).await.is_ok() {
            return Err(CapabilityError::InvalidInput(format!(
                "a VM named {name:?} already exists"
            )));
        }
        // Re-validate: the pid must still be a currently-unmanaged local VM
        // process — races (process exited, or got adopted by a
        // concurrent call) must not silently adopt the wrong thing.
        let discovered = self
            .host
            .discover_unmanaged(ctx)
            .await
            .into_iter()
            .find(|d| d.pid == pid)
            .ok_or_else(|| {
                CapabilityError::InvalidInput(format!(
                    "pid {pid} is not a currently-discoverable unmanaged qemu process"
                ))
            })?;

        let rec = core::VmRecord {
            spec: core::VmSpec {
                name: name.clone(),
                cpus: discovered.cpus.unwrap_or(0),
                memory_mb: discovered.memory_mb.unwrap_or(0),
                disk_gb: 0,
                image_url: format!("adopted://pid/{pid}"),
                image_sha256: None,
                image_kind: core::ImageKind::Qcow2,
            },
            vnc_display: 0,
            ssh_port: discovered.ssh_port.unwrap_or(0),
            vnc_password: String::new(),
            created_at: core::now_unix(),
            image_sha256: String::new(),
            origin: core::VmOrigin::Adopted,
        };
        self.host
            .save_record(ctx, &rec)
            .await
            .map_err(crate::host::cerr)?;
        Ok(json!({ "name": name, "pid": pid, "origin": "adopted" }))
    }
}

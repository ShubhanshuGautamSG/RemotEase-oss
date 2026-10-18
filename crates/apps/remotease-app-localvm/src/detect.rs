//! `localvm.detect` — what hypervisor this host can drive and the
//! predefined spec a one-click Deploy would launch. A missing QEMU is
//! data, not an error: the UI disables Deploy and shows the hint.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core;
use crate::host::Host;

pub struct DetectCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for DetectCapability {
    fn name(&self) -> &'static str {
        "localvm.detect"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::detect();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let d = self.host.detect();
        let available = d.qemu_bin.is_some() && d.qemu_img_bin.is_some();
        let hint = if available {
            if d.accel == "kvm" {
                None
            } else {
                Some(
                    "no usable /dev/kvm — the VM will run under TCG emulation (slower but works)"
                        .to_string(),
                )
            }
        } else {
            Some("QEMU not found — install qemu-system + qemu-img to deploy local VMs".to_string())
        };
        let default_entry = core::catalog_image(core::default_image_id_for_arch(&d.arch))
            .expect("default id is always valid");
        let images: Vec<Value> = core::CATALOG
            .iter()
            .map(|img| {
                json!({
                    "id": img.id,
                    "arch": img.arch,
                    "kind": img.kind,
                    "boot": img.boot,
                    "label": img.label,
                    "size_mb": img.size_mb,
                })
            })
            .collect();
        Ok(json!({
            "available": available,
            "qemu_bin": d.qemu_bin.map(|p| p.display().to_string()),
            "qemu_img_bin": d.qemu_img_bin.map(|p| p.display().to_string()),
            "accel": d.accel,
            "arch": d.arch,
            "fix_command": d.fix_command,
            "defaults": {
                "name": "desktop",
                "cpus": core::DEFAULT_CPUS,
                "memory_mb": core::DEFAULT_MEMORY_MB,
                "disk_gb": core::DEFAULT_DISK_GB,
                "image_url": default_entry.url,
                "image_sha256": default_entry.sha256,
                "image_kind": "iso",
            },
            "images": images,
            "hint": hint,
        }))
    }
}

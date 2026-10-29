//! `localvm.list`/`status`/`start`/`stop`/`console` — the non-job
//! lifecycle capabilities. Reads probe live state (pidfile + QMP);
//! `start`/`stop` launch or signal the QEMU process directly.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core;
use crate::host::{Host, cerr};

fn name_of(input: &Value) -> Result<String, CapabilityError> {
    let name = input
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| CapabilityError::InvalidInput("name is required".into()))?;
    if !core::valid_name(name) {
        return Err(CapabilityError::InvalidInput(format!(
            "invalid VM name {name:?}"
        )));
    }
    Ok(name.to_string())
}

/// Serialize a record + live state into the shape list/status return.
async fn vm_json(host: &Host, rec: &core::VmRecord) -> Value {
    let state = host.probe_state(&rec.spec.name).await;
    json!({
        "name": rec.spec.name,
        "state": state,
        "cpus": rec.spec.cpus,
        "memory_mb": rec.spec.memory_mb,
        "disk_gb": rec.spec.disk_gb,
        "image_kind": rec.spec.image_kind,
        "image_sha256": rec.image_sha256,
        "vnc_display": rec.vnc_display,
        "vnc_port": rec.vnc_port(),
        "ssh_port": rec.ssh_port,
        "created_at": rec.created_at,
    })
}

/// `localvm.list{}` → `{vms: [...]}`.
pub struct ListCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for ListCapability {
    fn name(&self) -> &'static str {
        "localvm.list"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::list();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let records = self.host.all_records(ctx).await.map_err(cerr)?;
        let mut vms = Vec::with_capacity(records.len());
        for rec in &records {
            vms.push(vm_json(&self.host, rec).await);
        }
        Ok(json!({ "vms": vms }))
    }
}

/// `localvm.status{name}` → one VM's record + live state.
pub struct StatusCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for StatusCapability {
    fn name(&self) -> &'static str {
        "localvm.status"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::name_scoped();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let name = name_of(&input)?;
        let rec = self.host.load_record(ctx, &name).await.map_err(cerr)?;
        Ok(vm_json(&self.host, &rec).await)
    }
}

/// `localvm.start{name}` — relaunch a stopped VM from its stored spec.
/// The data disk persists; the image is read back from the cache.
pub struct StartCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for StartCapability {
    fn name(&self) -> &'static str {
        "localvm.start"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::name_scoped();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let name = name_of(&input)?;
        let rec = self.host.load_record(ctx, &name).await.map_err(cerr)?;
        if rec.origin == core::VmOrigin::Adopted {
            return Err(CapabilityError::InvalidInput(format!(
                "VM {name:?} was adopted, not deployed by RemotEase — no known image/VNC setup to start or open a console with"
            )));
        }
        let state = self.host.probe_state(&name).await;
        if state != "stopped" {
            return Err(CapabilityError::InvalidInput(format!(
                "VM {name:?} is {state}, not stopped"
            )));
        }
        let hv = self.host.hypervisor().map_err(cerr)?;
        let image_path = self.host.image_path(&Host::image_key(&rec.spec));
        if !image_path.exists() {
            return Err(CapabilityError::Internal(format!(
                "cached image {} missing — redeploy the VM",
                image_path.display()
            )));
        }
        // The stored ports may have been claimed by something else (or
        // another VM) while this one was stopped — re-probe, allocate
        // fresh ones when they're gone, and persist the fix.
        let mut rec = rec;
        let port_free = |p: u16| std::net::TcpListener::bind(("127.0.0.1", p)).is_ok();
        let mut dirty = false;
        if !port_free(rec.ssh_port) {
            rec.ssh_port = Host::free_tcp_port().map_err(cerr)?;
            dirty = true;
        }
        if !port_free(rec.vnc_port()) {
            let in_use: HashSet<u16> = self
                .host
                .all_records(ctx)
                .await
                .map_err(cerr)?
                .iter()
                .filter(|r| r.spec.name != name)
                .map(|r| r.vnc_display)
                .collect();
            rec.vnc_display = Host::free_vnc_display(&in_use).map_err(cerr)?;
            dirty = true;
        }
        // Records from before VNC-auth get a password on first start.
        if rec.vnc_password.is_empty() {
            rec.vnc_password = core::gen_vnc_password();
            dirty = true;
        }
        if dirty {
            self.host.save_record(ctx, &rec).await.map_err(cerr)?;
        }
        let pid = self
            .host
            .launch(
                &hv,
                &rec.spec,
                &image_path,
                rec.vnc_display,
                rec.ssh_port,
                &rec.vnc_password,
            )
            .await
            .map_err(cerr)?;
        Ok(json!({ "name": name, "state": "running", "pid": pid }))
    }
}

/// `localvm.stop{name, force?}` — `system_powerdown` (ACPI, the guest
/// gets to shut down cleanly) or a forced QMP `quit`.
pub struct StopCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for StopCapability {
    fn name(&self) -> &'static str {
        "localvm.stop"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::stop();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let name = name_of(&input)?;
        self.host.load_record(ctx, &name).await.map_err(cerr)?;
        let force = input.get("force").and_then(Value::as_bool).unwrap_or(false);
        let state = self.host.stop(&name, force).await.map_err(cerr)?;
        Ok(json!({ "name": name, "state": state }))
    }
}

/// `localvm.console{name}` — how to see the VM's GUI: the loopback VNC
/// endpoint for native viewers, the browser-console WS path, and the
/// SSH hostfwd hint.
pub struct ConsoleCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for ConsoleCapability {
    fn name(&self) -> &'static str {
        "localvm.console"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::console();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let name = name_of(&input)?;
        let rec = self.host.load_record(ctx, &name).await.map_err(cerr)?;
        if rec.origin == core::VmOrigin::Adopted {
            return Err(CapabilityError::InvalidInput(format!(
                "VM {name:?} was adopted, not deployed by RemotEase — no known image/VNC setup to start or open a console with"
            )));
        }
        let state = self.host.probe_state(&name).await;
        Ok(json!({
            "vnc_host": "127.0.0.1",
            "vnc_port": rec.vnc_port(),
            "vnc_url": format!("vnc://127.0.0.1:{}", rec.vnc_port()),
            "vnc_password": rec.vnc_password,
            "ws_url": format!("/ws/localvm/{name}/vnc"),
            "ssh_port": rec.ssh_port,
            "ssh_hint": format!("ssh -p {} <user>@127.0.0.1", rec.ssh_port),
            "state": state,
        }))
    }
}

//! `dev.status` — the dev app's view of one box: its install row, a
//! live process probe, and the managed forward's URL.
//!
//! Everything here is best-effort past the row read: a dead box reports
//! `running:false`, and a forward that cannot be established (no key
//! credential, spawn failure, forward limit) reports `forward:null` —
//! a status call describes state, it never fails because state is bad.
//!
//! The forward lookup goes through `ssh.forward_status`, the
//! zero-side-effect read of `ForwardManager` state — never
//! `ssh.forward` itself, which materializes the managed keyfile and
//! spawns a tunnel when none exists. A status call describes state;
//! it must not create it.
//!
//! Every platform touch goes through the registry's primitives — the
//! same hop a wasm plugin's `cap_call` takes.

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core::{self, CoreError};

/// Map the shared core's errors onto this shell's error type — variants
/// line up one-to-one so the wire code matches the guest's.
fn cerr(e: CoreError) -> CapabilityError {
    match e {
        CoreError::InvalidInput(m) => CapabilityError::InvalidInput(m),
        CoreError::NotFound(m) => CapabilityError::NotFound(m),
        CoreError::Internal(m) => CapabilityError::Internal(m),
    }
}

/// The registry hop every platform access takes — same actor, same
/// audit, same flag checks as a direct caller or a plugin `cap_call`.
async fn cap(ctx: &CallCtx, name: &str, input: Value) -> Result<Value, CapabilityError> {
    ctx.registry.invoke_nested(ctx, name, input).await
}

/// `dev.status{vps_id} → {install, running, listening, forward}` — the
/// install record (or `null`), whether code-server answers on the box,
/// and the live forward's `{local_port, url}` (or `null`).
pub struct StatusCapability;

#[async_trait]
impl Capability for StatusCapability {
    fn name(&self) -> &'static str {
        "dev.status"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::status();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = core::vps_id(&input).map_err(cerr)?;
        let out = cap(ctx, "inventory.dev.get", json!({ "vps_id": vps_id })).await?;
        let install = out["install"].clone();

        // Never installed: the row is the app's source of truth, so
        // there is nothing to probe and nothing to forward — and no
        // reason to SSH into a box the app has no state for.
        if install.is_null() {
            return Ok(json!({
                "install": Value::Null,
                "running": false,
                "listening": false,
                "forward": Value::Null,
            }));
        }

        // Best-effort probe: a transport failure or dead box reports
        // `running:false`/`listening:false`, not a status error.
        let probe = cap(
            ctx,
            "ssh.exec",
            json!({ "vps_id": vps_id, "cmd": core::verify_cmd(core::REMOTE_PORT) }),
        )
        .await;
        let status = match probe {
            Ok(out) => core::status_parse(
                out["stdout"].as_str().unwrap_or_default(),
                out["exit_code"].as_i64() == Some(0),
            ),
            Err(_) => core::DevStatus {
                running: false,
                listening: false,
            },
        };

        // The managed forward for the dev port, read without
        // side effects — `ssh.forward_status` opens nothing and writes
        // no keyfile. Any failure degrades to `null` rather than
        // failing the read.
        let forward = match cap(
            ctx,
            "ssh.forward_status",
            json!({ "vps_id": vps_id, "remote_port": core::REMOTE_PORT }),
        )
        .await
        {
            Ok(out) => out["forward"].clone(),
            Err(_) => Value::Null,
        };

        Ok(json!({
            "install": install,
            "running": status.running,
            "listening": status.listening,
            "forward": forward,
        }))
    }
}

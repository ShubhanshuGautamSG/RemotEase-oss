//! `clis.list` — probe the catalog's CLIs on one managed box and
//! persist the observed state row.
//!
//! The flow: `inventory.vps.get` (an unknown box fails before any exec)
//! → `ssh.probe` (an unreachable box is an `invalid_input`, not a false
//! "nothing installed" — and no row write, so the last honest probe
//! survives) → one `ssh.exec` running the generated composite probe
//! (base64'd onto bash's stdin, one `name\tversion` line per tool) →
//! `inventory.clis.set` with the parsed record → reply with every
//! catalog tool's status.
//!
//! Not flagged: a read that happens to write its own cache row
//! destroys nothing the caller didn't ask it to describe. A dead probe
//! (nonzero exit, transport failure) surfaces as `internal` — the row
//! only ever stores observed truth.
//!
//! Every platform touch goes through the registry's primitives — the
//! same hop a wasm plugin's `cap_call` takes, so native and guest
//! produce identical audit and behavior.

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use remotease_app_dev::core::script_cmd;
use remotease_app_vps::core::clip;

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

/// The registry hop every platform access takes — same actor, same
/// audit, same flag checks as a direct caller or a plugin `cap_call`.
async fn cap(ctx: &CallCtx, name: &str, input: Value) -> Result<Value, CapabilityError> {
    ctx.registry.invoke_nested(ctx, name, input).await
}

/// `clis.list{vps_id}` → `{tools: [{name, installed, version}]}` — one
/// row per catalog tool, installed or not.
pub struct ListCapability;

#[async_trait]
impl Capability for ListCapability {
    fn name(&self) -> &'static str {
        "clis.list"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::list();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = core::vps_id(&input).map_err(cerr)?;

        // Fail fast on an unknown box — and before any remote exec.
        cap(ctx, "inventory.vps.get", json!({ "id": vps_id })).await?;

        // The box must answer before the probe script runs on it. A
        // clean "unreachable" verdict is an input problem; a transport
        // error (host-key change, dead SSH) propagates.
        match cap(ctx, "ssh.probe", json!({ "vps_id": vps_id })).await {
            Ok(out) if out["reachable"].as_bool() == Some(true) => {}
            Ok(_) | Err(CapabilityError::NotFound(_)) => {
                return Err(CapabilityError::InvalidInput(
                    "box unreachable — provision/import first".to_string(),
                ));
            }
            Err(e) => return Err(e),
        }

        // One exec: the composite probe script, base64'd onto bash.
        let script = core::probe_script();
        let out = cap(
            ctx,
            "ssh.exec",
            json!({ "vps_id": vps_id, "cmd": script_cmd(&script) }),
        )
        .await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "probe failed (exit {}): {}",
                out["exit_code"],
                clip(out["stderr"].as_str().unwrap_or_default())
            )));
        }

        let statuses = core::probe_statuses(out["stdout"].as_str().unwrap_or_default());

        // Persist the observed row before replying — a caller that
        // sees the reply can trust `inventory.clis.get` to agree.
        cap(
            ctx,
            "inventory.clis.set",
            json!({ "record": core::record(vps_id, &statuses) }),
        )
        .await?;

        Ok(json!({
            "tools": statuses.iter().map(|s| json!({
                "name": s.name,
                "installed": s.installed,
                "version": s.version,
            })).collect::<Vec<_>>(),
        }))
    }
}

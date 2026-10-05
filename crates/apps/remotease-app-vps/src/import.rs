//! `vps.import` and `vps.probe` — the front door of the golden path
//! (spec §7.1). Import brings a box under management with only its root
//! password; probe re-checks reachability and refreshes status,
//! reporting the row's pinned host-key fingerprint.
//!
//! The password the caller hands `vps.import` is stored under an opaque
//! `password:<ulid>` ref before the inventory row exists; the raw value is
//! never written to the database, never logged, and never returned.
//!
//! Every platform touch goes through the registry's primitive
//! capabilities (`secrets.put`, `inventory.vps.*`, `ssh.exec`) — the same
//! hop a wasm plugin's `cap_call` takes, so native and guest produce
//! identical audit and behavior.

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core::{self, CoreError, ProbeReport};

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
    ctx.registry.invoke(ctx.actor.clone(), name, input).await
}

/// Run the three probe commands through `ssh.exec` and assemble a
/// [`ProbeReport`]. `uname -sm` is required (its reply drives
/// [`core::uname_from_exec`]); the extras are best-effort. Any transport
/// failure — connect refused, auth, host-key mismatch — propagates as
/// the `ssh.exec` call's own error.
async fn probe_box(ctx: &CallCtx, vps_id: i64) -> Result<ProbeReport, CapabilityError> {
    let uname_out = cap(
        ctx,
        "ssh.exec",
        json!({ "vps_id": vps_id, "cmd": "uname -sm" }),
    )
    .await?;
    let uname = core::uname_from_exec(&uname_out).map_err(cerr)?;
    let os_release = best_effort(ctx, vps_id, "cat /etc/os-release").await;
    let ss = best_effort(ctx, vps_id, "ss -tln").await;
    Ok(core::probe_report(uname, os_release.as_ref(), ss.as_ref()))
}

/// Run a probe command; `None` on any failure — these fields are optional
/// enrichment, never the reachability signal.
async fn best_effort(ctx: &CallCtx, vps_id: i64, cmd: &str) -> Option<Value> {
    cap(ctx, "ssh.exec", json!({ "vps_id": vps_id, "cmd": cmd }))
        .await
        .ok()
}

/// `vps.import{ip, ssh_port?, root_password, name?}` — store the root
/// password under an opaque ref, create the inventory row, then probe over
/// password auth. A box that cannot be reached keeps its row (flagged
/// `unreachable`) and fails the call naming the row id.
pub struct ImportCapability;

#[async_trait]
impl Capability for ImportCapability {
    fn name(&self) -> &'static str {
        "vps.import"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::import();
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
        let parsed = core::import_input(&input).map_err(cerr)?;

        // The password leaves the call input only for the secrets store —
        // sealed immediately under an opaque ref.
        let put = cap(
            ctx,
            "secrets.put",
            json!({ "kind": "password", "value": parsed.root_password }),
        )
        .await?;
        let password_ref = put["ref"]
            .as_str()
            .ok_or_else(|| internal("secrets.put reply missing ref"))?;

        let row = cap(
            ctx,
            "inventory.vps.add",
            json!({
                "name": parsed.name,
                "provider": null,
                "ip": parsed.ip,
                "ssh_port": parsed.ssh_port,
                "ssh_user": "root",
                "password_ref": password_ref,
            }),
        )
        .await?;
        let vps_id = row["id"]
            .as_i64()
            .ok_or_else(|| internal("inventory.vps.add reply missing id"))?;

        // Probe over password auth; the first connect pins the host key.
        match probe_box(ctx, vps_id).await {
            Ok(report) => {
                let row = cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": vps_id, "status": "reachable" }),
                )
                .await?;
                Ok(json!({
                    "vps": row,
                    "probe": report.to_json(),
                }))
            }
            Err(e) => {
                let _ = cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": vps_id, "status": "unreachable" }),
                )
                .await;
                Err(internal(format!(
                    "vps {vps_id} recorded but unreachable: {e}"
                )))
            }
        }
    }
}

/// `vps.probe{vps_id}` — re-run the reachability probe on a managed box
/// and refresh its status (`reachable`/`unreachable`), echoing the row's
/// stored `host_key_fp`. The pin itself only rotates through
/// `inventory.vps.set_host_key`; a changed host key fails hard via
/// `ssh.exec`'s pinning, surfacing the fingerprints to the caller.
pub struct ProbeCapability;

#[async_trait]
impl Capability for ProbeCapability {
    fn name(&self) -> &'static str {
        "vps.probe"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::probe();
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
        let vps_id = core::vps_id(&input).map_err(cerr)?;
        // Fail fast on an unknown row rather than probing nothing.
        cap(ctx, "inventory.vps.get", json!({ "id": vps_id })).await?;

        match probe_box(ctx, vps_id).await {
            Ok(report) => {
                cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": vps_id, "status": "reachable" }),
                )
                .await?;
                let row = cap(ctx, "inventory.vps.get", json!({ "id": vps_id })).await?;
                Ok(json!({
                    "vps_id": vps_id,
                    "status": "reachable",
                    "host_key_fp": row["host_key_fp"],
                    "uname": report.uname,
                    "distro_id": report.distro_id,
                    "listening_ports": report.listening_ports,
                }))
            }
            Err(e) => {
                let _ = cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": vps_id, "status": "unreachable" }),
                )
                .await;
                Err(internal(format!("vps {vps_id} unreachable: {e}")))
            }
        }
    }
}

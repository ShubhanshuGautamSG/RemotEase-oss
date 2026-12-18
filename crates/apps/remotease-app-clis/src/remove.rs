//! `clis.remove` — take a catalog CLI off a managed box as a durable,
//! approval-gated job.
//!
//! Mirrors `dev.uninstall`: the job parks at the `remove` checkpoint —
//! the approval gate — before any remote exec runs. Past the gate it
//! runs the generated teardown script (guarded, always-exit-0: an
//! absent tool is a valid teardown), re-probes the one tool, then
//! rewrites the persisted `clis` row to match the probe — dropped when
//! gone, kept (with its fresh version) when a binary outside the
//! managed prefix survives. A teardown that fails leaves the row
//! untouched: the row only ever describes observed remote reality.
//!
//! `destructive: true` + `requires_approval`: removing software is
//! irreversible. `long_running`: an npm/pip teardown can take a while.
//! The same `inventory.vps.get` fail-fast as `clis.install` keeps an
//! unknown box from parking a doomed approval gate.
//!
//! Every platform touch goes through the registry's primitives — the
//! same hop a wasm plugin's `cap_call` takes, so native and guest
//! produce identical audit and behavior.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};

use remotease_app_dev::core::script_cmd;
use remotease_app_vps::core::clip;

use crate::core::{self, CoreError, OpInput};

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

/// `clis.remove{vps_id, tool}` → `{job_id}` — submits the durable
/// teardown job. Destructive and approval-gated: the job's `remove`
/// checkpoint sits ahead of every remote removal.
pub struct RemoveCapability;

#[async_trait]
impl Capability for RemoveCapability {
    fn name(&self) -> &str {
        "clis.remove"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::remove();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: true,
            human_only: false,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let parsed = core::op_input(&input).map_err(cerr)?;

        // Fail fast on an unknown VPS rather than submitting a doomed
        // job a human would have to approve before it fails.
        let vps = cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id })).await?;
        let box_name = vps["name"].as_str().unwrap_or("").to_string();

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(RemoveJob {
                    input: parsed,
                    box_name,
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    // Removing software needs a human's yes.
                    requires_approval: true,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The durable job `clis.remove` submits — `remove` is the approval
/// gate before any remote teardown.
struct RemoveJob {
    input: OpInput,
    box_name: String,
}

#[async_trait]
impl JobHandler for RemoveJob {
    fn summary(&self) -> Option<String> {
        let target = if self.box_name.is_empty() {
            format!("box #{}", self.input.vps_id)
        } else {
            format!("box {}", self.box_name)
        };
        Some(format!("Remove {} from {target}", self.input.tool.name))
    }

    fn destructive_steps(&self) -> Vec<String> {
        vec![core::REMOVE_STEP.to_string()]
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let vps_id = self.input.vps_id;
        let tool = self.input.tool;

        // Say what's about to go — a best-effort row read names the
        // recorded version; the read failing can't block a teardown.
        // Display only: the row write below is `merge_tool`'s atomic
        // per-tool fold, not this snapshot — a sibling install landing
        // while this job parks at the gate is never erased.
        let stored = match cap(ctx, "inventory.clis.get", json!({ "vps_id": vps_id })).await {
            Ok(out) if !out["record"].is_null() => Some(out["record"].clone()),
            _ => None,
        };
        let what = stored
            .as_ref()
            .and_then(|r| r["tools"].as_array())
            .into_iter()
            .flatten()
            .find(|t| t["name"].as_str() == Some(tool.name))
            .and_then(|t| t["version"].as_str())
            .map(|v| format!("{v} — "))
            .unwrap_or_default();
        job.log(&format!(
            "clis.remove on vps {vps_id} — removing {} ({what}{})",
            tool.name, tool.binary,
        ))
        .await?;

        // The approval gate — no remote `rm` may run before this line.
        job.checkpoint(core::REMOVE_STEP).await?;

        // The generated teardown crosses as base64 on bash's stdin —
        // guarded and always-exit-0, so a nonzero exit means the
        // transport or bash itself broke, not "nothing to remove".
        let script = core::remove_script(tool);
        let out = self.exec(ctx, &script_cmd(&script)).await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "remove script failed (exit {}): {}",
                out["exit_code"],
                clip(out["stderr"].as_str().unwrap_or_default())
            )));
        }
        let report = out["stdout"].as_str().unwrap_or_default().trim();
        if !report.is_empty() {
            job.log(&clip(report)).await?;
        }

        // Re-probe the one tool: the row is rewritten to what the box
        // reports — a surviving binary (one outside the managed prefix)
        // stays recorded, with its fresh version.
        let probe = self.exec(ctx, &script_cmd(&core::probe_one(tool))).await?;
        if probe["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "re-probe failed (exit {}): {}",
                probe["exit_code"],
                clip(probe["stderr"].as_str().unwrap_or_default())
            )));
        }
        let probed = core::probe_one_result(probe["stdout"].as_str().unwrap_or_default());
        let (installed, version) = match probed {
            Some(version) => (true, version),
            None => (false, None),
        };
        if installed {
            job.log(&format!(
                "{} is still present on the box — a binary outside the managed prefix survived the teardown",
                tool.binary
            ))
            .await?;
        }

        // The row only changes after the remote state it describes was
        // observed — it must never claim a teardown that didn't happen.
        // `merge_tool` folds this tool's re-probe into the row
        // server-side, atomically — no stale whole-record write can
        // erase a sibling tool's entry committed while this job parked
        // at the approval gate.
        cap(
            ctx,
            "inventory.clis.merge_tool",
            json!({
                "vps_id": vps_id,
                "tool": tool.name,
                "installed": installed,
                "version": version.clone(),
            }),
        )
        .await?;
        job.log("clis row updated").await?;

        Ok(json!({
            "vps_id": vps_id,
            "tool": tool.name,
            "installed": installed,
            "version": version,
        }))
    }
}

impl RemoveJob {
    async fn exec(&self, ctx: &CallCtx, cmd: &str) -> Result<Value, CapabilityError> {
        let mut input = json!({ "vps_id": self.input.vps_id, "cmd": cmd });
        if let Some(user) = &self.input.user {
            input["user"] = json!(user);
        }
        cap(ctx, "ssh.exec", input).await
    }
}

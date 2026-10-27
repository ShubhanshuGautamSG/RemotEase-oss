//! `dev.uninstall` — tear code-server off a managed box as a durable,
//! approval-gated job.
//!
//! Mirrors `market.destroy`: the job parks at the `uninstall`
//! checkpoint — the approval gate — before any remote `rm` runs. Past
//! the gate it runs the generated teardown script (itself guarded and
//! always-exit-0), stops the box's forwards best-effort — a broken or
//! absent tunnel never blocks a teardown — then removes the
//! `inventory.dev` row, in that order, so the row only disappears
//! after the remote state it describes does.
//!
//! `destructive: true` + `requires_approval`: removing software and
//! state is irreversible. `long_running`: the remote script can take a
//! while. The same `inventory.vps.get` fail-fast as `dev.setup` keeps
//! an unknown box from submitting a doomed approval gate.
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

use remotease_app_vps::core::clip;

use crate::core::{self, CoreError, UninstallInput};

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

/// `dev.uninstall{vps_id}` → `{job_id}` — submits the durable teardown
/// job. Destructive and approval-gated: the job's `uninstall`
/// checkpoint sits ahead of every remote `rm`.
pub struct UninstallCapability;

#[async_trait]
impl Capability for UninstallCapability {
    fn name(&self) -> &'static str {
        "dev.uninstall"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::uninstall();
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
        let parsed = core::uninstall_input(&input).map_err(cerr)?;

        // Fail fast on an unknown VPS rather than submitting a doomed
        // job a human would have to approve before it fails.
        cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id })).await?;

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(UninstallJob { input: parsed }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    // Removing software and state needs a human's yes.
                    requires_approval: true,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The durable job `dev.uninstall` submits — `uninstall` is the
/// approval gate before any remote removal.
struct UninstallJob {
    input: UninstallInput,
}

#[async_trait]
impl JobHandler for UninstallJob {
    fn destructive_steps(&self) -> Vec<String> {
        vec![core::UNINSTALL_STEP.to_string()]
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        // Say what's about to go — a best-effort row read names the
        // installed version; the read failing can't block a teardown.
        let what = match cap(
            ctx,
            "inventory.dev.get",
            json!({ "vps_id": self.input.vps_id }),
        )
        .await
        {
            Ok(out) => match out["install"]["version"].as_str() {
                Some(version) => format!("code-server {version}"),
                None => "code-server".to_string(),
            },
            Err(_) => "code-server".to_string(),
        };
        job.log(&format!(
            "dev.uninstall on vps {} — removing {what}, its service or supervisor, the box's forwards, and the install row",
            self.input.vps_id
        ))
        .await?;

        // The approval gate — no remote `rm` may run before this line.
        job.checkpoint(core::UNINSTALL_STEP).await?;

        // The generated script crosses as base64 on bash's stdin —
        // same transport as the install script.
        let script = core::uninstall_script(core::REMOTE_PORT);
        let mut exec_input = json!({
            "vps_id": self.input.vps_id,
            "cmd": core::script_cmd(&script),
        });
        if let Some(user) = &self.input.user {
            exec_input["user"] = json!(user);
        }
        let out = cap(ctx, "ssh.exec", exec_input).await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "uninstall script failed (exit {}): {}",
                out["exit_code"],
                clip(out["stderr"].as_str().unwrap_or_default())
            )));
        }
        // The script's own report of what it removed is the job's
        // record of the teardown.
        let report = out["stdout"].as_str().unwrap_or_default().trim();
        if !report.is_empty() {
            job.log(&clip(report)).await?;
        }

        // Best-effort: the forward dies with the teardown anyway, so a
        // failure here is logged, never fatal — but never dropped
        // silently either.
        match cap(
            ctx,
            "ssh.forward_stop",
            json!({ "vps_id": self.input.vps_id }),
        )
        .await
        {
            Ok(out) => {
                job.log(&format!(
                    "forward stop: {} stopped",
                    out["stopped"].as_i64().unwrap_or(0)
                ))
                .await?;
            }
            Err(e) => {
                job.log(&format!("forward stop failed: {e}")).await?;
            }
        }

        // Last: the row only leaves after the remote state it described
        // is gone — it must never claim a teardown that didn't happen.
        let out = cap(
            ctx,
            "inventory.dev.remove",
            json!({ "vps_id": self.input.vps_id }),
        )
        .await?;
        job.log("install row removed").await?;
        Ok(json!({
            "vps_id": self.input.vps_id,
            "removed": out["removed"].as_bool().unwrap_or(false),
        }))
    }
}

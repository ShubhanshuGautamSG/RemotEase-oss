//! `clis.install` / `clis.upgrade` — put a catalog CLI onto a managed
//! box (or move it to the latest release) as a durable job.
//!
//! The job: re-check the inventory row → `ssh.probe` (a dead box fails
//! the job before any exec) → run the generated install/upgrade script
//! (base64'd onto bash's stdin; the managed-node bootstrap and the
//! npm/pip download all run on the box, never host-side) → a
//! single-tool re-probe (a script that exits 0 without the binary on
//! PATH lied — the job fails and no row claims it) → merge the
//! observed state into the `clis` scope row via `inventory.clis.set`.
//!
//! Not approval-gated: installing software the caller named spends
//! nothing and destroys nothing (`flags.long_running` only — `claude
//! install` and an `npm -g` fetch can take minutes).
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

/// `clis.install{vps_id, tool}` → `{job_id}` — submits the durable
/// install job.
pub struct InstallCapability;

/// `clis.upgrade{vps_id, tool}` → `{job_id}` — same job shape as
/// install; the generated script targets the latest release.
pub struct UpgradeCapability;

/// The install/upgrade pair share everything but the verb — `submit`
/// takes the capability's own name for `JobMeta` so audit rows name the
/// capability the caller actually invoked.
async fn submit(
    ctx: &CallCtx,
    self_name: &str,
    input: Value,
    verb: &'static str,
) -> Result<Value, CapabilityError> {
    let parsed = core::op_input(&input).map_err(cerr)?;

    // Fail fast on an unknown VPS rather than submitting a doomed job.
    let vps = cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id })).await?;
    let box_name = vps["name"].as_str().unwrap_or("").to_string();

    let job_id = ctx
        .jobs
        .submit(
            Arc::new(ToolJob {
                input: parsed,
                verb,
                box_name,
            }),
            JobMeta {
                capability: self_name.to_string(),
                input_hash: input_hash(&input),
                actor: ctx.actor.clone(),
                // Not approval-gated: nothing is spent or destroyed.
                requires_approval: false,
            },
        )
        .await?;
    Ok(json!({ "job_id": job_id }))
}

#[async_trait]
impl Capability for InstallCapability {
    fn name(&self) -> &str {
        "clis.install"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::install();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: false,
            human_only: false,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        submit(ctx, self.name(), input, "install").await
    }
}

#[async_trait]
impl Capability for UpgradeCapability {
    fn name(&self) -> &str {
        "clis.upgrade"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::upgrade();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: false,
            human_only: false,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        submit(ctx, self.name(), input, "upgrade").await
    }
}

/// The durable job both capabilities submit. No destructive steps:
/// every `job.checkpoint` it records is progress only.
struct ToolJob {
    input: OpInput,
    /// `"install"` or `"upgrade"` — selects the generated script and
    /// names the error text.
    verb: &'static str,
    box_name: String,
}

#[async_trait]
impl JobHandler for ToolJob {
    fn summary(&self) -> Option<String> {
        let target = if self.box_name.is_empty() {
            format!("box #{}", self.input.vps_id)
        } else {
            format!("box {}", self.box_name)
        };
        Some(format!(
            "{} {} on {target}",
            capitalise(self.verb),
            self.input.tool.name
        ))
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let vps_id = self.input.vps_id;
        let tool = self.input.tool;

        // The row must still exist — the box may have been removed
        // between submission and run.
        cap(ctx, "inventory.vps.get", json!({ "id": vps_id })).await?;

        job.log(&format!("clis.{} {} on vps {vps_id}", self.verb, tool.name))
            .await?;

        // The box must answer before anything runs on it. A transport
        // error (e.g. a host-key change) propagates; a clean
        // "unreachable" verdict — or the row having vanished — is an
        // input problem.
        match cap(ctx, "ssh.probe", json!({ "vps_id": vps_id })).await {
            Ok(out) if out["reachable"].as_bool() == Some(true) => {}
            Ok(_) | Err(CapabilityError::NotFound(_)) => {
                return Err(CapabilityError::InvalidInput(
                    "box unreachable — provision/import first".to_string(),
                ));
            }
            Err(e) => return Err(e),
        }

        // The generated script crosses as base64 on bash's stdin — the
        // toolchain bootstrap and package download run on the box, in
        // one exec.
        let script = match self.verb {
            "upgrade" => core::upgrade_script(tool),
            _ => core::install_script(tool),
        };
        let out = self.exec(ctx, &script_cmd(&script)).await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "{} script failed (exit {}): {}",
                self.verb,
                out["exit_code"],
                clip(out["stderr"].as_str().unwrap_or_default())
            )));
        }

        // Verify: the script's own exit-0 is not proof — re-probe the
        // one tool. A clean exit without the binary on PATH means the
        // box lied; no row may claim the install.
        let probe = self.exec(ctx, &script_cmd(&core::probe_one(tool))).await?;
        if probe["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "re-probe failed (exit {}): {}",
                probe["exit_code"],
                clip(probe["stderr"].as_str().unwrap_or_default())
            )));
        }
        let version = match core::probe_one_result(probe["stdout"].as_str().unwrap_or_default()) {
            Some(version) => version,
            None => {
                return Err(internal(format!(
                    "verify failed: {} is not on PATH after {}",
                    tool.binary, self.verb
                )));
            }
        };

        // Fold this tool's observed state into the stored row
        // server-side — `merge_tool` read-modify-writes inside the cap,
        // so a sibling job that landed while this one ran is never
        // clobbered by a stale whole-record write.
        cap(
            ctx,
            "inventory.clis.merge_tool",
            json!({
                "vps_id": vps_id,
                "tool": tool.name,
                "installed": true,
                "version": version.clone(),
            }),
        )
        .await?;

        job.log(&format!("{} complete — {}", self.verb, tool.name))
            .await?;
        Ok(json!({
            "vps_id": vps_id,
            "tool": tool.name,
            "installed": true,
            "version": version,
        }))
    }
}

impl ToolJob {
    async fn exec(&self, ctx: &CallCtx, cmd: &str) -> Result<Value, CapabilityError> {
        let mut input = json!({ "vps_id": self.input.vps_id, "cmd": cmd });
        if let Some(user) = &self.input.user {
            input["user"] = json!(user);
        }
        cap(ctx, "ssh.exec", input).await
    }
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

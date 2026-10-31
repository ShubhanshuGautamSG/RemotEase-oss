//! `util.gh_runner.remove` — deregister and fully remove a previously
//! installed runner, as a durable, approval-gated job (the inverse of
//! `util.gh_runner.setup`).
//!
//! The whole operation is one destructive step: `deregister_and_remove`
//! talks to GitHub's API before touching the box, so the entire recipe
//! parks for approval before anything executes — there is no safe partial
//! prefix to run unattended first (unlike setup, which has four idempotent
//! steps before the gate).
//!
//! The removal token is held only in this handler's memory, exactly like
//! `setup`'s registration token — see that module's doc for the full
//! redaction contract this job follows identically.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_recipes::Vars;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};

use crate::core::{self, CoreError, GhRunnerRecord};
use remotease_recipes::run_recipe_steps;

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn cerr(e: CoreError) -> CapabilityError {
    match e {
        CoreError::InvalidInput(m) => CapabilityError::InvalidInput(m),
        CoreError::NotFound(m) => CapabilityError::NotFound(m),
        CoreError::Internal(m) => CapabilityError::Internal(m),
    }
}

async fn cap(ctx: &CallCtx, name: &str, input: Value) -> Result<Value, CapabilityError> {
    ctx.registry.invoke_nested(ctx, name, input).await
}

/// The recipe is written as root commands. For a non-root login each one is
/// handed to `sudo -n` (never prompts) inside `sh -c`, so `&&`, redirects and
/// `$(…)` in a step keep their meaning and the whole step is elevated. Same
/// pattern as `vps.harden`'s `wrap_sudo`.
fn wrap_sudo(cmd: &str) -> String {
    format!("sudo -n sh -c {}", remotease_recipes::shq(cmd))
}

/// `util.gh_runner.remove{vps_id, name, token} -> {job_id}`.
pub struct RemoveCapability;

#[async_trait]
impl Capability for RemoveCapability {
    fn name(&self) -> &'static str {
        "util.gh_runner.remove"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "description": "Deregister and fully remove a previously installed GH runner. The whole operation requires approval.",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "name": { "type": "string" },
                    "token": { "type": "string", "description": "A short-lived removal token from the repo/org settings." },
                    "dry_run": { "type": "boolean", "default": false, "description": "Preview the steps without executing anything." }
                },
                "required": ["vps_id", "name", "token"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: true,
            human_only: false,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let parsed = core::remove_input(&input).map_err(cerr)?;
        cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id })).await?;

        let record: Option<GhRunnerRecord> = ctx
            .inventory
            .kv(core::KV_SCOPE)
            .get(&core::kv_key(parsed.vps_id, &parsed.name))
            .await
            .map_err(|e| internal(format!("reading runner record: {e}")))?;
        let record = record.ok_or_else(|| {
            CapabilityError::NotFound(format!(
                "no gh_runner named {:?} on vps {}",
                parsed.name, parsed.vps_id
            ))
        })?;

        let recipe = core::gh_runner_remove_recipe().map_err(cerr)?;

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(RemoveJob {
                    vps_id: parsed.vps_id,
                    name: parsed.name,
                    token: parsed.token,
                    dry_run: parsed.dry_run,
                    record,
                    recipe,
                    sudo: std::sync::atomic::AtomicBool::new(false),
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    // A dry run executes nothing, so nothing needs approval.
                    requires_approval: !parsed.dry_run,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

struct RemoveJob {
    vps_id: i64,
    name: String,
    /// In-memory only — never persisted/logged/returned.
    token: String,
    dry_run: bool,
    record: GhRunnerRecord,
    recipe: remotease_recipes::Recipe,
    /// Set at run time: the box signs in as a non-root user, so every recipe
    /// command is run through `sudo -n sh -c '…'` (see [`wrap_sudo`]).
    sudo: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl JobHandler for RemoveJob {
    fn destructive_steps(&self) -> Vec<String> {
        vec!["deregister_and_remove".to_string()]
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let vps = cap(ctx, "inventory.vps.get", json!({ "id": self.vps_id })).await?;
        let ssh_user = vps["ssh_user"].as_str().unwrap_or("root").to_string();
        if ssh_user != "root" {
            let probe = cap(
                ctx,
                "ssh.exec",
                json!({ "vps_id": self.vps_id, "cmd": "sudo -n true" }),
            )
            .await?;
            if probe["exit_code"].as_i64() != Some(0) {
                return Err(internal(format!(
                    "this box signs in as `{ssh_user}`, and `sudo` asks for a password (or is missing). \
                     Removing a gh_runner needs passwordless sudo for that user or a root login — \
                     nothing was changed"
                )));
            }
            self.sudo.store(true, std::sync::atomic::Ordering::Relaxed);
            job.log(&format!(
                "signing in as {ssh_user}; running steps with sudo"
            ))
            .await?;
        }

        let mut vars = Vars::new();
        vars.insert("user", "github-runner");
        vars.insert("runner_name", &self.name);
        vars.insert("work_dir", &self.record.work_dir);

        if self.dry_run {
            let steps = self.recipe.render_for_log(&vars);
            return Ok(json!({
                "dry_run": true,
                "recipe": self.recipe.name,
                "version": self.recipe.version,
                "checksum": self.recipe.checksum,
                "steps": remotease_recipes::steps_json(&steps),
            }));
        }

        let mut secrets = Vars::new();
        secrets.insert("token", &self.token);

        let exec_steps = self.recipe.render_for_exec(&vars, &secrets);
        let log_steps = self.recipe.render_for_log(&vars);

        job.log(&format!(
            "gh_runner remove on vps {} with recipe {}@{} ({})",
            self.vps_id, self.recipe.name, self.recipe.version, self.recipe.checksum
        ))
        .await?;

        let exec_fn = |cmd: String| async move { self.exec(ctx, &cmd).await };
        run_recipe_steps(&exec_steps, &log_steps, job, exec_fn).await?;

        ctx.inventory
            .kv(core::KV_SCOPE)
            .delete(&core::kv_key(self.vps_id, &self.name))
            .await
            .map_err(|e| internal(format!("deleting runner record: {e}")))?;

        job.log("gh_runner remove complete").await?;
        Ok(json!({ "vps_id": self.vps_id, "name": self.name, "removed": true }))
    }
}

impl RemoveJob {
    async fn exec(&self, ctx: &CallCtx, cmd: &str) -> Result<Value, CapabilityError> {
        let cmd = if self.sudo.load(std::sync::atomic::Ordering::Relaxed) {
            wrap_sudo(cmd)
        } else {
            cmd.to_string()
        };
        cap(
            ctx,
            "ssh.exec",
            json!({ "vps_id": self.vps_id, "cmd": cmd }),
        )
        .await
    }
}

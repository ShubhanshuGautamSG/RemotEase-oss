//! `util.gh_runner.setup` — install, configure, register, and start a
//! self-hosted GitHub Actions runner on a managed box as a durable job.
//!
//! The job runs the checksummed `gh-runner-setup` recipe over `ssh.exec`.
//! `register_and_start` is the approval gate: it installs the systemd
//! service that lets the box execute arbitrary CI-triggered code, so the
//! job parks there until a human approves — the same shape as
//! `vps.harden`'s `lockout`.
//!
//! The registration token is held only in this handler's memory. It reaches
//! the box solely through the recipe's `secret_vars` interpolation into the
//! `configure` step's `ssh.exec` command; every logged/checkpointed form is
//! rendered through `render_for_log`, which redacts it to `***`, and the
//! audit table stores only the input hash — so the raw token is never
//! persisted, logged, or returned.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_recipes::Vars;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};

use crate::core::{self, CoreError, GhRunnerRecord};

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

/// `util.gh_runner.setup{vps_id, repo_url, token, name?, labels?} -> {job_id}`.
pub struct SetupCapability;

#[async_trait]
impl Capability for SetupCapability {
    fn name(&self) -> &'static str {
        "util.gh_runner.setup"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "description": "Install + register a self-hosted GitHub Actions runner on a managed box. Gated: register_and_start awaits approval.",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "repo_url": { "type": "string", "description": "https://github.com/<owner>/<repo>" },
                    "token": { "type": "string", "description": "A short-lived runner registration token from the repo/org settings." },
                    "name": { "type": "string", "description": "Runner name — ^[a-z0-9][a-z0-9-]{0,31}$ (default \"default\")" },
                    "labels": { "type": "string", "description": "Comma-separated labels (default \"self-hosted\")" }
                },
                "required": ["vps_id", "repo_url", "token"],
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
        CapabilityFlags { destructive: true, human_only: false, long_running: true }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let parsed = core::setup_input(&input).map_err(cerr)?;
        // Fail fast on an unknown box rather than submitting a doomed job.
        cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id })).await?;

        // The `configure` step skips re-running `config.sh` once `.runner`
        // exists, so reusing a name against a different repo would silently
        // desync the stored record from what the box is actually registered
        // to. Reject it up front instead.
        let existing: Option<GhRunnerRecord> = ctx
            .inventory
            .kv(core::KV_SCOPE)
            .get(&core::kv_key(parsed.vps_id, &parsed.name))
            .await
            .map_err(|e| internal(format!("reading runner record: {e}")))?;
        if let Some(existing) = &existing
            && existing.repo_url != parsed.repo_url
        {
            return Err(CapabilityError::InvalidInput(format!(
                "gh_runner {:?} on vps {} is already registered to {}; remove it first or choose a different name",
                parsed.name, parsed.vps_id, existing.repo_url
            )));
        }

        let recipe = core::gh_runner_setup_recipe().map_err(cerr)?;

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(SetupJob {
                    vps_id: parsed.vps_id,
                    repo_url: parsed.repo_url,
                    name: parsed.name,
                    labels: parsed.labels,
                    token: parsed.token,
                    recipe,
                    sudo: std::sync::atomic::AtomicBool::new(false),
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    requires_approval: true,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

struct SetupJob {
    vps_id: i64,
    repo_url: String,
    name: String,
    labels: String,
    /// In-memory only — see the module doc. Never persisted/logged/returned.
    token: String,
    recipe: remotease_recipes::Recipe,
    /// Set at run time: the box signs in as a non-root user, so every recipe
    /// command is run through `sudo -n sh -c '…'` (see [`wrap_sudo`]).
    sudo: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl JobHandler for SetupJob {
    fn destructive_steps(&self) -> Vec<String> {
        vec!["register_and_start".to_string()]
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        // The row must still exist (the box may have been removed between
        // submit and run).
        let vps = cap(ctx, "inventory.vps.get", json!({ "id": self.vps_id })).await?;

        // Pick the pinned runner asset for the box's arch (no elevation
        // needed — a plain read).
        let uname = self.exec(ctx, "uname -m").await?;
        if uname["exit_code"].as_i64() != Some(0) {
            return Err(internal("could not read remote arch (uname -m)"));
        }
        let arch = uname["stdout"].as_str().unwrap_or_default();
        let release = core::runner_release(arch).map_err(cerr)?;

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
                     GH runner setup needs passwordless sudo for that user or a root login — \
                     nothing was changed"
                )));
            }
            self.sudo.store(true, std::sync::atomic::Ordering::Relaxed);
            job.log(&format!("signing in as {ssh_user}; running steps with sudo"))
                .await?;
        }

        let work_dir = format!("/opt/gh-runner/{}", self.name);

        let mut vars = Vars::new();
        vars.insert("user", "github-runner");
        vars.insert("repo_url", &self.repo_url);
        vars.insert("runner_name", &self.name);
        vars.insert("labels", &self.labels);
        vars.insert("tarball_url", release.url);
        vars.insert("runner_sha256", release.sha256);
        vars.insert("work_dir", &work_dir);
        let mut secrets = Vars::new();
        secrets.insert("token", &self.token);

        let exec_steps = self.recipe.render_for_exec(&vars, &secrets);
        let log_steps = self.recipe.render_for_log(&vars);

        job.log(&format!(
            "gh_runner setup on vps {} with recipe {}@{} ({})",
            self.vps_id, self.recipe.name, self.recipe.version, self.recipe.checksum
        ))
        .await?;

        for (exec_step, log_step) in exec_steps.iter().zip(log_steps.iter()) {
            // Checkpoint first: a destructive step parks here for approval.
            job.checkpoint(&exec_step.name).await?;
            self.exec_step(ctx, job, exec_step, log_step).await?;
        }

        // `svc.sh install` generates the real unit name from the registered
        // repo/org plus the runner name — it writes that name to `.service`
        // in the work dir. Read it back rather than guessing, so `status`
        // and `remove` query the unit that actually exists.
        let service_file = self.exec(ctx, &format!("cat {work_dir}/.service")).await?;
        if service_file["exit_code"].as_i64() != Some(0) {
            return Err(internal(
                "could not read the installed service name (.service file missing)",
            ));
        }
        let service_name = service_file["stdout"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .trim_end_matches(".service")
            .to_string();

        let record = GhRunnerRecord {
            vps_id: self.vps_id,
            name: self.name.clone(),
            repo_url: self.repo_url.clone(),
            labels: self.labels.clone(),
            runner_version: release.version.to_string(),
            work_dir,
            service_name,
            installed_at: now_unix(),
            status: "installed".to_string(),
        };
        ctx.inventory
            .kv(core::KV_SCOPE)
            .set(&core::kv_key(self.vps_id, &self.name), &record)
            .await
            .map_err(|e| internal(format!("persisting runner record: {e}")))?;

        job.log("gh_runner setup complete").await?;
        Ok(serde_json::to_value(&record).unwrap_or(Value::Null))
    }
}

impl SetupJob {
    /// Run one rendered step: `check` (exit 0 ⇒ already applied ⇒ skip),
    /// then `run`, then `verify`. The REAL command (`exec_step`) goes to
    /// `ssh.exec`; only the REDACTED command (`log_step`) is ever logged.
    async fn exec_step(
        &self,
        ctx: &CallCtx,
        job: &dyn JobRun,
        exec_step: &remotease_recipes::RenderedStep,
        log_step: &remotease_recipes::RenderedStep,
    ) -> Result<(), CapabilityError> {
        if let Some(check) = &exec_step.check {
            let out = self.exec(ctx, check).await?;
            if out["exit_code"].as_i64() == Some(0) {
                job.log(&format!("{}: already applied", log_step.name)).await?;
                return Ok(());
            }
        }
        job.log(&format!("{}: {}", log_step.name, log_step.run)).await?;
        let out = self.exec(ctx, &exec_step.run).await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "step {} failed (exit {}): {}",
                log_step.name,
                out["exit_code"],
                remotease_app_vps::core::clip(out["stderr"].as_str().unwrap_or(""))
            )));
        }
        if let Some(verify) = &exec_step.verify {
            let out = self.exec(ctx, verify).await?;
            if out["exit_code"].as_i64() != Some(0) {
                return Err(internal(format!(
                    "step {} failed verification (exit {}): {}",
                    log_step.name,
                    out["exit_code"],
                    remotease_app_vps::core::clip(out["stderr"].as_str().unwrap_or(""))
                )));
            }
        }
        job.log(&format!("{}: ok", log_step.name)).await?;
        Ok(())
    }

    async fn exec(&self, ctx: &CallCtx, cmd: &str) -> Result<Value, CapabilityError> {
        let cmd = if self.sudo.load(std::sync::atomic::Ordering::Relaxed) {
            wrap_sudo(cmd)
        } else {
            cmd.to_string()
        };
        cap(ctx, "ssh.exec", json!({ "vps_id": self.vps_id, "cmd": cmd })).await
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

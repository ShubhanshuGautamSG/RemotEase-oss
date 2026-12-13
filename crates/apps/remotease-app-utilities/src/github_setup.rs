//! `util.github.setup` — give a managed box working GitHub access for its
//! SSH login user: install `gh`, sign it in with an access token, run
//! `gh auth setup-git`, and optionally set the commit identity.
//!
//! The job parks at the `login` step until a human approves, because that
//! step stores a GitHub credential on the box. The token is held only in
//! this handler's memory and reaches the box on the `login` command's
//! stdin, so it is never on a command line, in the job log, or in the
//! audit table (which stores the input hash). On the box, `gh` keeps it in
//! its own config for that user.
//!
//! Every step is safe to repeat, so retrying is just running it again; a
//! new token replaces the old sign-in.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_recipes::{Recipe, RenderedStep, Vars, run_recipe_steps};
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};

use crate::core::CoreError;
use crate::github::{self, GhRelease, GithubSetupInput};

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

/// The recipe's steps for this run, without `git_identity` when no identity
/// was given. No var is secret, so one rendering serves both exec and log.
fn render(recipe: &Recipe, input: &GithubSetupInput, release: GhRelease) -> Vec<RenderedStep> {
    let (name, email) = input.identity.clone().unwrap_or_default();
    let mut vars = Vars::new();
    vars.insert("tarball_url", release.url);
    vars.insert("gh_sha256", release.sha256);
    vars.insert("gh_dir", release.dir);
    vars.insert("git_name", name);
    vars.insert("git_email", email);
    let mut steps = recipe.render_for_log(&vars);
    if input.identity.is_none() {
        steps.retain(|s| s.name != github::IDENTITY_STEP);
    }
    steps
}

/// `util.github.setup{vps_id, token, git_name?, git_email?, dry_run?} -> {job_id}`.
pub struct GithubSetupCapability;

#[async_trait]
impl Capability for GithubSetupCapability {
    fn name(&self) -> &str {
        "util.github.setup"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "description": "Install gh on a managed box and sign its SSH user in to GitHub so git can pull and push. Gated: login awaits approval.",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "token": { "type": "string", "description": "A GitHub access token. It is stored on the box by gh." },
                    "git_name": { "type": "string", "description": "git user.name (give with git_email, or neither)" },
                    "git_email": { "type": "string", "description": "git user.email (give with git_name, or neither)" },
                    "dry_run": { "type": "boolean", "default": false, "description": "Preview the steps without executing anything." }
                },
                "required": ["vps_id", "token"],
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
        let parsed = github::github_setup_input(&input).map_err(cerr)?;
        // Fail fast on an unknown box rather than submitting a doomed job.
        cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id })).await?;
        let recipe = github::github_setup_recipe().map_err(cerr)?;
        let requires_approval = !parsed.dry_run;
        let job_id = ctx
            .jobs
            .submit(
                Arc::new(GithubSetupJob {
                    input: parsed,
                    recipe,
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    requires_approval,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

struct GithubSetupJob {
    input: GithubSetupInput,
    recipe: Recipe,
}

#[async_trait]
impl JobHandler for GithubSetupJob {
    fn destructive_steps(&self) -> Vec<String> {
        vec![github::LOGIN_STEP.to_string()]
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let vps_id = self.input.vps_id;
        if self.input.dry_run {
            // A preview never touches the box, so assume the common arch.
            let release = github::gh_release("Linux x86_64").map_err(cerr)?;
            let steps = render(&self.recipe, &self.input, release);
            return Ok(json!({
                "dry_run": true,
                "recipe": self.recipe.name,
                "version": self.recipe.version,
                "checksum": self.recipe.checksum,
                "steps": remotease_recipes::steps_json(&steps),
            }));
        }

        let uname = cap(
            ctx,
            "ssh.exec",
            json!({ "vps_id": vps_id, "cmd": "uname -sm" }),
        )
        .await?;
        if uname["exit_code"].as_i64() != Some(0) {
            return Err(CapabilityError::Internal(
                "could not read the box's OS and arch (uname -sm)".to_string(),
            ));
        }
        let release =
            github::gh_release(uname["stdout"].as_str().unwrap_or_default()).map_err(cerr)?;
        let steps = render(&self.recipe, &self.input, release);
        let login_cmd = steps
            .iter()
            .find(|s| s.name == github::LOGIN_STEP)
            .map(|s| s.run.clone())
            .ok_or_else(|| CapabilityError::Internal("recipe has no login step".to_string()))?;

        job.log(&format!(
            "GitHub setup on vps {vps_id} with recipe {}@{} ({})",
            self.recipe.name, self.recipe.version, self.recipe.checksum
        ))
        .await?;

        let login_cmd = login_cmd.as_str();
        let exec_fn = |cmd: String| async move {
            let mut input = json!({ "vps_id": vps_id, "cmd": cmd });
            if cmd == login_cmd {
                input["stdin"] = json!(format!("{}\n", self.input.token));
            }
            cap(ctx, "ssh.exec", input).await
        };
        run_recipe_steps(&steps, &steps, job, exec_fn).await?;

        job.log("GitHub setup complete").await?;
        Ok(json!({ "vps_id": vps_id, "gh_version": github::pinned_version() }))
    }
}

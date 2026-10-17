//! `vps.harden` — the golden-path job: generate a deploy keypair, run the
//! checksummed `ubuntu-harden` recipe over SSH, verify the new login from a
//! *second* connection, and only then — behind the approval gate — disable
//! the old access path.
//!
//! Abort rules (spec §8/§9): any failed step before `lockout` fails the job
//! with the box untouched in its prior state; a failed `verify_new_login`
//! additionally restores the row's previous credentials and reports that the
//! box is still reachable as root.
//!
//! Every platform touch inside the job — ssh, secrets, inventory — goes
//! through the registry's primitive capabilities (`ssh.exec`, `ssh.probe`,
//! `secrets.new_key`, `inventory.vps.*`), the same hop a wasm plugin's
//! `cap_call` takes. Only `job.log`/`job.checkpoint` stay direct: they are
//! job-runner plumbing, not platform services.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};

use crate::core::{self, CoreError};
use crate::recipe::{Recipe, RenderedStep, Vars};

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

/// The `vps.harden` capability. Submits a durable job; destructive steps
/// only execute after the job's approval checkpoint.
pub struct HardenCapability;

#[async_trait]
impl Capability for HardenCapability {
    fn name(&self) -> &'static str {
        "vps.harden"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::harden();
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
        let parsed = core::harden_input(&input).map_err(cerr)?;

        // Fail fast on an unknown VPS rather than submitting a doomed job.
        let row = cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id })).await?;

        // The recipe creates the sudo user and installs packages by running
        // commands directly, so it needs a root login. A box that already
        // signs in as another user (a cloud image's `ubuntu`, or one this
        // recipe hardened earlier) would only fail halfway — say so now.
        if let Some(user) = row["ssh_user"].as_str().filter(|u| *u != "root") {
            return Err(CapabilityError::InvalidInput(format!(
                "this box signs in as `{user}`, not root. Hardening prepares a fresh \
                 root-login box (it creates a sudo user, firewall and key-only SSH), so there is \
                 nothing for it to do here"
            )));
        }

        let recipe = core::ubuntu_harden_recipe().map_err(cerr)?;

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(HardenJob {
                    vps_id: parsed.vps_id,
                    dry_run: parsed.dry_run,
                    recipe,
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

struct HardenJob {
    vps_id: i64,
    dry_run: bool,
    recipe: Recipe,
}

#[async_trait]
impl JobHandler for HardenJob {
    /// The recipe's `destructive` steps are the approval gates — `lockout`
    /// for the shipped recipe.
    fn destructive_steps(&self) -> Vec<String> {
        core::gated_steps(&self.recipe)
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let vps = cap(ctx, "inventory.vps.get", json!({ "id": self.vps_id }))
            .await
            .map_err(|e| internal(format!("vps {}: {e}", self.vps_id)))?;
        let vps_name = vps["name"].as_str().unwrap_or("").to_string();
        let vps_port = vps["ssh_port"].as_u64().unwrap_or(0) as u16;
        let prior_status = vps["status"].clone();

        if self.dry_run {
            let vars = Vars {
                name: vps_name,
                user: core::DEPLOY_USER.to_string(),
                ssh_port: vps_port,
                pubkey: core::DRY_RUN_PUBKEY.to_string(),
            };
            let steps = self.recipe.render(&vars);
            return Ok(json!({
                "dry_run": true,
                "recipe": self.recipe.name,
                "version": self.recipe.version,
                "checksum": self.recipe.checksum,
                "steps": core::steps_json(&steps),
            }));
        }

        cap(
            ctx,
            "inventory.vps.set_status",
            json!({ "id": self.vps_id, "status": "hardening" }),
        )
        .await
        .map_err(|e| internal(format!("set status: {e}")))?;

        // Any error from here — a step, a checkpoint, a log write, the
        // final commit — must restore the pre-run status or the row sits
        // at `hardening` forever.
        match self.run_recipe(ctx, job, &vps).await {
            Ok(out) => Ok(out),
            Err(e) => {
                let _ = cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": self.vps_id, "status": prior_status }),
                )
                .await;
                Err(e)
            }
        }
    }
}

impl HardenJob {
    /// Everything after the `hardening` status flip: the deploy keypair,
    /// the rendered recipe (checkpoints + steps), and the final
    /// credential/status commit. Errors propagate to `run`, which
    /// restores the prior status.
    async fn run_recipe(
        &self,
        ctx: &CallCtx,
        job: &dyn JobRun,
        vps: &Value,
    ) -> Result<Value, CapabilityError> {
        job.log(&format!(
            "hardening vps {} with recipe {}@{} ({})",
            self.vps_id, self.recipe.name, self.recipe.version, self.recipe.checksum
        ))
        .await?;

        // Generate the post-harden login: an ed25519 keypair whose private
        // half goes straight into the secrets store as an opaque ref —
        // keygen and sealing both happen inside `secrets.new_key`.
        let new_key = cap(ctx, "secrets.new_key", json!({ "label": "remotease" })).await?;
        let key_ref = new_key["ref"]
            .as_str()
            .ok_or_else(|| internal("secrets.new_key reply missing ref"))?
            .to_string();
        let pubkey = new_key["public_key"]
            .as_str()
            .ok_or_else(|| internal("secrets.new_key reply missing public_key"))?
            .to_string();
        job.log(&format!("generated deploy key {key_ref}")).await?;

        let vars = Vars {
            name: vps["name"].as_str().unwrap_or("").to_string(),
            user: core::DEPLOY_USER.to_string(),
            ssh_port: vps["ssh_port"].as_u64().unwrap_or(0) as u16,
            pubkey,
        };
        let rendered = self.recipe.render(&vars);

        let mut steps_run: Vec<String> = Vec::new();
        for step in &rendered {
            job.checkpoint(&step.name).await?;
            if step.name == core::VERIFY_STEP {
                self.verify_new_login(ctx, job, vps, &vars, &key_ref).await
            } else {
                self.exec_step(ctx, job, step).await
            }?;
            steps_run.push(step.name.clone());
        }

        // The recipe ran clean — `lockout` has disabled the old path, so
        // commit the verified deploy+key identity to the row and mark the
        // box hardened.
        cap(
            ctx,
            "inventory.vps.set_credentials",
            json!({ "id": self.vps_id, "ssh_user": vars.user, "key_ref": key_ref }),
        )
        .await
        .map_err(|e| internal(format!("set credentials: {e}")))?;
        cap(
            ctx,
            "inventory.vps.set_status",
            json!({ "id": self.vps_id, "status": "hardened" }),
        )
        .await
        .map_err(|e| internal(format!("set status: {e}")))?;
        job.log("hardened").await?;
        Ok(json!({
            "vps_id": self.vps_id,
            "hardened": true,
            "user": vars.user,
            "key_ref": key_ref,
            "steps_run": steps_run,
        }))
    }

    /// Execute one rendered step via `ssh.exec`: `check` first (exit 0 ⇒
    /// already applied ⇒ skip), then `run`, then `verify` — a non-zero
    /// exit anywhere the step requires success aborts the job.
    async fn exec_step(
        &self,
        ctx: &CallCtx,
        job: &dyn JobRun,
        step: &RenderedStep,
    ) -> Result<(), CapabilityError> {
        if step.run.is_empty() {
            // A job-level step this handler does not recognize — its YAML
            // carries no remote command and nothing was executed.
            job.log(&format!("{}: no remote command", step.name))
                .await?;
            return Ok(());
        }
        if let Some(check) = &step.check {
            let out = self.exec(ctx, check).await?;
            if out["exit_code"].as_i64() == Some(0) {
                job.log(&format!("{}: already applied", step.name)).await?;
                return Ok(());
            }
        }
        let out = self.exec(ctx, &step.run).await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "step {} failed (exit {}): {}",
                step.name,
                out["exit_code"],
                core::clip(out["stderr"].as_str().unwrap_or(""))
            )));
        }
        if let Some(verify) = &step.verify {
            let out = self.exec(ctx, verify).await?;
            if out["exit_code"].as_i64() != Some(0) {
                return Err(internal(format!(
                    "step {} failed verification (exit {}): {}",
                    step.name,
                    out["exit_code"],
                    core::clip(out["stderr"].as_str().unwrap_or(""))
                )));
            }
        }
        job.log(&format!("{}: ok", step.name)).await?;
        Ok(())
    }

    async fn exec(&self, ctx: &CallCtx, cmd: &str) -> Result<Value, CapabilityError> {
        cap(
            ctx,
            "ssh.exec",
            json!({ "vps_id": self.vps_id, "cmd": cmd }),
        )
        .await
    }

    /// The lockout rule: prove the NEW credentials work on a second
    /// connection before any step may disable the old path. Flips the row to
    /// `deploy` + the generated key so `ssh.probe`'s fresh connection tests
    /// them — then, on success, flips the row back: `ssh.exec` opens a
    /// connection per call with whatever creds the row names, and the
    /// remaining steps (`lockout`) must still run on the old access path.
    /// The verified identity is committed to the row once the recipe has
    /// run. On failure restores the previous credentials and status —
    /// leaving the box exactly as it was.
    async fn verify_new_login(
        &self,
        ctx: &CallCtx,
        job: &dyn JobRun,
        vps: &Value,
        vars: &Vars,
        key_ref: &str,
    ) -> Result<(), CapabilityError> {
        cap(
            ctx,
            "inventory.vps.set_credentials",
            json!({ "id": self.vps_id, "ssh_user": vars.user, "key_ref": key_ref }),
        )
        .await
        .map_err(|e| internal(format!("set credentials: {e}")))?;
        job.log(&format!("verifying second login as {}", vars.user))
            .await?;
        let probe = cap(ctx, "ssh.probe", json!({ "vps_id": self.vps_id })).await;
        let verified = matches!(&probe, Ok(out) if out["reachable"].as_bool() == Some(true));
        // Restore the old access path either way — a verified flip-back is
        // the "return to working creds" case, a failed probe's restore the
        // "stranded creds" case; the row must always name creds that work.
        let restore = cap(
            ctx,
            "inventory.vps.set_credentials",
            json!({
                "id": self.vps_id,
                "ssh_user": vps["ssh_user"],
                "key_ref": vps["key_ref"],
                "password_ref": vps["password_ref"],
            }),
        )
        .await;
        if verified {
            restore.map_err(|e| internal(format!("restore credentials: {e}")))?;
            job.log("new login verified").await?;
            return Ok(());
        }
        let _ = restore;
        let _ = cap(
            ctx,
            "inventory.vps.set_status",
            json!({ "id": self.vps_id, "status": vps["status"] }),
        )
        .await;
        let why = match &probe {
            Ok(out) => out["error"]
                .as_str()
                .unwrap_or("probe reported unreachable")
                .to_string(),
            Err(e) => e.to_string(),
        };
        Err(internal(format!(
            "verify_new_login failed: {why}; the box is still reachable as root — no lockout step ran"
        )))
    }
}

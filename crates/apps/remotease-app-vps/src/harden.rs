//! `vps.harden` — the golden-path job: generate a deploy keypair, run the
//! checksummed `ubuntu-harden` recipe over SSH, verify the new login from a
//! *second* connection, and only then — behind the approval gate — disable
//! the old access path.
//!
//! Abort rules (spec §8/§9): any failed step before `lockout` fails the job
//! with the box untouched in its prior state; a failed `verify_new_login`
//! additionally restores the row's previous credentials and reports that the
//! box is still reachable as root.

use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use remotease_inventory::VpsStatus;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use remotease_secrets::{SecretKind, SecretRef};
use remotease_ssh::SshPool;
use russh::keys::{Algorithm, PrivateKey};
use serde_json::{Value, json};

use crate::recipe::{Recipe, RenderedStep, Vars};

/// The recipe document embedded in the binary — parsed per call so a
/// corrupt file surfaces as a capability error, never a panic.
const UBUNTU_HARDEN_YML: &[u8] = include_bytes!("../recipes/ubuntu-harden.yml");

/// The sudo user the recipe creates and post-harden logins authenticate as.
const DEPLOY_USER: &str = "deploy";

/// The recipe step the job itself executes via [`SshPool::verify_probe`].
/// Its `run` is empty in the YAML: nothing executes on the pooled session.
const VERIFY_STEP: &str = "verify_new_login";

/// Placeholder pubkey for dry-run rendering — the real keypair is generated
/// inside the real run and never exists during a preview.
const DRY_RUN_PUBKEY: &str = "ssh-ed25519 <generated-at-run> remotease";

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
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
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "dry_run": { "type": "boolean", "default": false }
                },
                "required": ["vps_id"],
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
        let vps_id = input["vps_id"].as_i64().ok_or_else(|| {
            CapabilityError::InvalidInput("vps_id must be an integer".to_string())
        })?;
        let dry_run = input["dry_run"].as_bool().unwrap_or(false);

        // Fail fast on an unknown VPS rather than submitting a doomed job.
        ctx.inventory.get_vps(vps_id).await.map_err(|e| match e {
            remotease_inventory::InventoryError::NotFound(id) => {
                CapabilityError::NotFound(format!("vps {id}"))
            }
            other => internal(other.to_string()),
        })?;

        let recipe = Recipe::load(UBUNTU_HARDEN_YML)
            .map_err(|e| internal(format!("embedded recipe unreadable: {e}")))?;

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(HardenJob {
                    vps_id,
                    dry_run,
                    recipe,
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    // A dry run executes nothing, so nothing needs approval.
                    requires_approval: !dry_run,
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
        self.recipe
            .steps
            .iter()
            .filter(|s| s.destructive)
            .map(|s| s.name.clone())
            .collect()
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let vps = ctx
            .inventory
            .get_vps(self.vps_id)
            .await
            .map_err(|e| internal(format!("vps {}: {e}", self.vps_id)))?;

        if self.dry_run {
            let vars = Vars {
                name: vps.name.clone(),
                user: DEPLOY_USER.to_string(),
                ssh_port: vps.ssh_port,
                pubkey: DRY_RUN_PUBKEY.to_string(),
            };
            let steps = self.recipe.render(&vars);
            return Ok(json!({
                "dry_run": true,
                "recipe": self.recipe.name,
                "version": self.recipe.version,
                "checksum": self.recipe.checksum,
                "steps": steps_json(&steps),
            }));
        }

        ctx.inventory
            .set_status(self.vps_id, VpsStatus::Hardening)
            .await
            .map_err(|e| internal(format!("set status: {e}")))?;
        job.log(&format!(
            "hardening vps {} with recipe {}@{} ({})",
            self.vps_id, self.recipe.name, self.recipe.version, self.recipe.checksum
        ))
        .await?;

        let pool = SshPool::new(Arc::clone(&ctx.secrets), ctx.inventory.clone());

        // Generate the post-harden login: an ed25519 keypair whose private
        // half goes straight into the secrets store as an opaque ref.
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .map_err(|e| internal(format!("keygen failed: {e}")))?;
        let pubkey = key
            .public_key()
            .to_openssh()
            .map_err(|e| internal(format!("pubkey encode failed: {e}")))?;
        let pem = key
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .map_err(|e| internal(format!("key encode failed: {e}")))?;
        let key_ref = {
            let secrets = Arc::clone(&ctx.secrets);
            tokio::task::spawn_blocking(move || secrets.put(SecretKind::SshKey, pem.as_bytes()))
                .await
                .map_err(|e| internal(format!("secrets put panicked: {e}")))?
                .map_err(|e| internal(format!("could not store generated key: {e}")))?
        };
        job.log(&format!("generated deploy key {key_ref}")).await?;

        let vars = Vars {
            name: vps.name.clone(),
            user: DEPLOY_USER.to_string(),
            ssh_port: vps.ssh_port,
            pubkey,
        };
        let rendered = self.recipe.render(&vars);

        let mut steps_run: Vec<String> = Vec::new();
        for step in &rendered {
            job.checkpoint(&step.name).await?;
            let result = if step.name == VERIFY_STEP {
                self.verify_new_login(ctx, job, &pool, &vps, &vars, &key_ref)
                    .await
            } else {
                self.exec_step(&pool, job, step).await
            };
            if let Err(e) = result {
                // A failed recipe leaves the box mid-harden — restore the
                // pre-run status so the row doesn't sit at `hardening`
                // forever (verify_new_login already restored creds when it
                // was the failure; this covers every other step).
                let _ = ctx.inventory.set_status(self.vps_id, vps.status).await;
                return Err(e);
            }
            steps_run.push(step.name.clone());
        }

        ctx.inventory
            .set_status(self.vps_id, VpsStatus::Hardened)
            .await
            .map_err(|e| internal(format!("set status: {e}")))?;
        job.log("hardened").await?;
        Ok(json!({
            "vps_id": self.vps_id,
            "hardened": true,
            "user": vars.user,
            "key_ref": key_ref.0,
            "steps_run": steps_run,
        }))
    }
}

impl HardenJob {
    /// Execute one rendered step on the pooled connection: `check` first
    /// (exit 0 ⇒ already applied ⇒ skip), then `run`, then `verify` — a
    /// non-zero exit anywhere the step requires success aborts the job.
    async fn exec_step(
        &self,
        pool: &SshPool,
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
            let out = self.exec(pool, check).await?;
            if out.exit == 0 {
                job.log(&format!("{}: already applied", step.name)).await?;
                return Ok(());
            }
        }
        let out = self.exec(pool, &step.run).await?;
        if out.exit != 0 {
            return Err(internal(format!(
                "step {} failed (exit {}): {}",
                step.name,
                out.exit,
                clip(&out.stderr)
            )));
        }
        if let Some(verify) = &step.verify {
            let out = self.exec(pool, verify).await?;
            if out.exit != 0 {
                return Err(internal(format!(
                    "step {} failed verification (exit {}): {}",
                    step.name,
                    out.exit,
                    clip(&out.stderr)
                )));
            }
        }
        job.log(&format!("{}: ok", step.name)).await?;
        Ok(())
    }

    async fn exec(
        &self,
        pool: &SshPool,
        cmd: &str,
    ) -> Result<remotease_ssh::ExecOutput, CapabilityError> {
        pool.exec(self.vps_id, cmd)
            .await
            .map_err(|e| internal(format!("ssh exec failed: {e}")))
    }

    /// The lockout rule: prove the NEW credentials work on a second
    /// connection before any step may disable the old path. Flips the row to
    /// `deploy` + the generated key, probes with [`SshPool::verify_probe`]
    /// (which bypasses the pooled session), and on failure restores the
    /// previous credentials and status — leaving the box exactly as it was.
    async fn verify_new_login(
        &self,
        ctx: &CallCtx,
        job: &dyn JobRun,
        pool: &SshPool,
        vps: &remotease_inventory::Vps,
        vars: &Vars,
        key_ref: &SecretRef,
    ) -> Result<(), CapabilityError> {
        ctx.inventory
            .set_credentials(self.vps_id, &vars.user, Some(key_ref))
            .await
            .map_err(|e| internal(format!("set credentials: {e}")))?;
        job.log(&format!("verifying second login as {}", vars.user))
            .await?;
        match pool.verify_probe(self.vps_id).await {
            Ok(()) => {
                job.log("new login verified").await?;
                Ok(())
            }
            Err(e) => {
                // Restore the old access path: the row must keep pointing at
                // credentials that actually work.
                let _ = ctx
                    .inventory
                    .set_credentials(self.vps_id, &vps.ssh_user, vps.key_ref.as_ref())
                    .await;
                let _ = ctx.inventory.set_status(self.vps_id, vps.status).await;
                let mut msg = String::new();
                let _ = write!(
                    msg,
                    "verify_new_login failed: {e}; the box is still reachable as root — no lockout step ran"
                );
                Err(internal(msg))
            }
        }
    }
}

fn steps_json(steps: &[RenderedStep]) -> Value {
    Value::Array(
        steps
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "check": s.check,
                    "run": s.run,
                    "verify": s.verify,
                    "destructive": s.destructive,
                })
            })
            .collect(),
    )
}

/// Bounded stderr for failure messages — a remote box could echo back an
/// arbitrarily large blob, and the message lands in the `failed` row.
fn clip(s: &str) -> String {
    s.trim().chars().take(256).collect()
}

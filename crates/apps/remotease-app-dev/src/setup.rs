//! `dev.setup` — install code-server on a managed box as a durable job.
//!
//! The job: re-check the inventory row → `ssh.probe` (a dead box is an
//! `invalid_input`, not a doomed run) → `uname -m` → [`core::detect_arch`]
//! → run the generated install script (transported as a base64 payload
//! piped to `bash`'s stdin — never raw shell text) → `verify_cmd` →
//! `inventory.dev.set`. A failure anywhere past the row lookup still
//! writes the row with `status:"failed"` — unless a prior `installed`
//! row exists: a failed reinstall must never strand a working service
//! by flipping its record to failed while the box still runs fine.
//!
//! Not approval-gated: installing software the caller asked for spends
//! nothing and destroys nothing (`flags.long_running` only). The
//! code-server download itself runs on the box, never host-side.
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

use crate::core::{self, CoreError, SetupInput};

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

/// `dev.setup{vps_id, workspace?, release_url?}` → `{job_id}` — submits
/// the durable install job. Long-running but not destructive and not
/// gated: it installs what the caller asked for.
pub struct SetupCapability;

#[async_trait]
impl Capability for SetupCapability {
    fn name(&self) -> &'static str {
        "dev.setup"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::setup();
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
        let parsed = core::setup_input(&input).map_err(cerr)?;

        // Fail fast on an unknown VPS rather than submitting a doomed job.
        cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id })).await?;

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(SetupJob { input: parsed }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    // Not approval-gated: nothing is spent or destroyed.
                    requires_approval: false,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The durable job `dev.setup` submits. No destructive steps: every
/// `job.checkpoint` it records is progress only, never an approval gate.
struct SetupJob {
    input: SetupInput,
}

#[async_trait]
impl JobHandler for SetupJob {
    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        // The row must still exist — the box may have been removed
        // between submission and run.
        cap(ctx, "inventory.vps.get", json!({ "id": self.input.vps_id })).await?;
        match self.install(ctx, job).await {
            Ok(out) => Ok(out),
            Err(e) => {
                // A repeat setup that fails must not overwrite a
                // working install's row — but only when the recorded
                // release verifiably still serves the port. The failed
                // attempt may have already deleted the release dir
                // (`rm -rf` before extraction) or repointed the
                // launcher, and an `installed` row for a dead release
                // would make `dev.open` lie.
                let prior = cap(
                    ctx,
                    "inventory.dev.get",
                    json!({ "vps_id": self.input.vps_id }),
                )
                .await
                .ok()
                .map(|out| out["install"].clone());
                let prior_installed =
                    prior.as_ref().and_then(|i| i["status"].as_str()) == Some("installed");
                if prior_installed {
                    let release_dir = prior
                        .as_ref()
                        .and_then(|i| i["release_dir"].as_str().map(str::to_owned));
                    let still_serves = match release_dir.as_deref() {
                        Some(dir) => match core::verify_release_cmd(core::REMOTE_PORT, dir) {
                            Ok(cmd) => self
                                .exec(ctx, &cmd)
                                .await
                                .map(|o| o["exit_code"].as_i64() == Some(0))
                                .unwrap_or(false),
                            Err(_) => false,
                        },
                        None => false,
                    };
                    if still_serves {
                        job.log("prior installed row preserved — this attempt failed")
                            .await?;
                        return Err(e);
                    }
                    job.log("prior installed release no longer serves — recording this attempt as failed")
                        .await?;
                }
                // The row records the attempt: any failure past the row
                // lookup lands `failed` so `dev.status` can show it. If
                // that write itself fails, the job log keeps it visible
                // — never a silent `let _`.
                if let Err(set_err) = cap(
                    ctx,
                    "inventory.dev.set",
                    json!({
                        "install": core::install_record(
                            self.input.vps_id,
                            self.input.workspace.as_deref(),
                            "failed",
                            self.version_label(),
                            None,
                        )
                    }),
                )
                .await
                {
                    let _ = job
                        .log(&format!(
                            "failed to record the failed install row: {set_err}"
                        ))
                        .await;
                }
                Err(e)
            }
        }
    }
}

impl SetupJob {
    /// The version the install record and job log carry — the pinned
    /// release by default, or what a `release_url` override names.
    fn version_label(&self) -> &str {
        match &self.input.release_url {
            Some(url) => core::release_version(url),
            None => core::CODE_SERVER_VERSION,
        }
    }

    async fn install(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.log(&format!("dev.setup on vps {}", self.input.vps_id))
            .await?;

        // The box must answer before anything runs on it. A transport
        // error (e.g. a host-key change) propagates; a clean "unreachable"
        // verdict — or the row having vanished — is an input problem.
        match cap(ctx, "ssh.probe", json!({ "vps_id": self.input.vps_id })).await {
            Ok(out) if out["reachable"].as_bool() == Some(true) => {}
            Ok(_) | Err(CapabilityError::NotFound(_)) => {
                return Err(CapabilityError::InvalidInput(
                    "box unreachable — provision/import first".to_string(),
                ));
            }
            Err(e) => return Err(e),
        }

        let arch = self.exec_ok(ctx, "uname -m").await?;
        let arch = core::detect_arch(arch["stdout"].as_str().unwrap_or_default()).map_err(cerr)?;
        let version = self.version_label();
        let url = match &self.input.release_url {
            Some(url) => url.clone(),
            None => core::release_url(&core::ReleaseSpec {
                version: version.to_string(),
                arch: arch.to_string(),
            }),
        };
        job.log(&format!("installing code-server {version} ({arch})"))
            .await?;

        // The generated script crosses as base64 on bash's stdin — the
        // download and service setup all run on the box, in one exec.
        let script = core::install_script(&url, core::REMOTE_PORT).map_err(cerr)?;
        let out = self.exec(ctx, &core::script_cmd(&script)).await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "install script failed (exit {}): {}",
                out["exit_code"],
                clip(out["stderr"].as_str().unwrap_or_default())
            )));
        }
        let release_dir = core::parse_release_dir(out["stdout"].as_str().unwrap_or_default());
        if release_dir.is_none() {
            job.log(
                "install script reported no release-dir — reinstall verification won't be possible",
            )
            .await?;
        }

        // Verify: pgrep is the hard check; the healthz curl only logs —
        // a fresh box may still be booting the service.
        let verify = self.exec(ctx, &core::verify_cmd(core::REMOTE_PORT)).await?;
        let status = core::status_parse(
            verify["stdout"].as_str().unwrap_or_default(),
            verify["exit_code"].as_i64() == Some(0),
        );
        if !status.running {
            return Err(internal(
                "verification failed: code-server is not running".to_string(),
            ));
        }
        if !status.listening {
            job.log("healthz not answering yet — the service may still be booting")
                .await?;
        }

        cap(
            ctx,
            "inventory.dev.set",
            json!({
                "install": core::install_record(
                    self.input.vps_id,
                    self.input.workspace.as_deref(),
                    "installed",
                    version,
                    release_dir.as_deref(),
                )
            }),
        )
        .await?;
        job.log("code-server installed").await?;
        Ok(json!({
            "vps_id": self.input.vps_id,
            "installed": true,
        }))
    }

    /// `ssh.exec` that must exit 0 — the reply is passed through on
    /// success so callers can read stdout.
    async fn exec_ok(&self, ctx: &CallCtx, cmd: &str) -> Result<Value, CapabilityError> {
        let out = self.exec(ctx, cmd).await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "{cmd} failed (exit {}): {}",
                out["exit_code"],
                clip(out["stderr"].as_str().unwrap_or_default())
            )));
        }
        Ok(out)
    }

    async fn exec(&self, ctx: &CallCtx, cmd: &str) -> Result<Value, CapabilityError> {
        let mut input = json!({ "vps_id": self.input.vps_id, "cmd": cmd });
        if let Some(user) = &self.input.user {
            input["user"] = json!(user);
        }
        cap(ctx, "ssh.exec", input).await
    }
}

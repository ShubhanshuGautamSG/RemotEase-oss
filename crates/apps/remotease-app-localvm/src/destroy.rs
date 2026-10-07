//! `localvm.destroy` — the only capability that deletes VM state, and
//! therefore the only gated one: a durable `destructive` + `human_only`
//! job parked at the `destroy` checkpoint until a human approves. The
//! guest may hold unsaved work; disk removal is not recoverable.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};

use crate::core::{self, DESTROY_STEP};
use crate::host::{Host, cerr};

/// `localvm.destroy{name}` → `{job_id}` — submits the gated teardown
/// job. The capability call itself only validates and parks.
pub struct DestroyCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for DestroyCapability {
    fn name(&self) -> &'static str {
        "localvm.destroy"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::destroy();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: true,
            // An agent may not even queue a teardown — same rule as
            // `dev.uninstall`/`provider.delete`.
            human_only: true,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| CapabilityError::InvalidInput("name is required".into()))?
            .to_string();
        if !core::valid_name(&name) {
            return Err(CapabilityError::InvalidInput(format!(
                "invalid VM name {name:?}"
            )));
        }
        // Fail fast on an unknown VM rather than submitting a doomed job.
        self.host.load_record(ctx, &name).await.map_err(cerr)?;

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(DestroyJob {
                    host: self.host.clone(),
                    name,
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

struct DestroyJob {
    host: Arc<Host>,
    name: String,
}

#[async_trait]
impl JobHandler for DestroyJob {
    fn destructive_steps(&self) -> Vec<String> {
        vec![DESTROY_STEP.to_string()]
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let name = &self.name;
        job.log(&format!("localvm.destroy {name}")).await?;

        // The approval gate comes first — a denied or abandoned destroy
        // must not have already force-quit the guest and lost its state.
        job.checkpoint(DESTROY_STEP).await?;

        // A stopped VM still destroys cleanly — power off is best-effort.
        job.log("powering off (forced quit)").await?;
        match self.host.stop(name, true).await {
            Ok(state) => job.log(&format!("qemu: {state}")).await?,
            Err(e) => {
                job.log(&format!("qemu quit failed ({e:?}) — continuing"))
                    .await?
            }
        }

        // Never delete state out from under a live QEMU: give the quit a
        // moment to land, and keep the VM (and its record) if it hasn't —
        // a retry is safe, an orphaned process with its disk unlinked isn't.
        let mut state = self.host.probe_state(name).await;
        for _ in 0..4 {
            if state == "stopped" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            state = self.host.probe_state(name).await;
        }
        if state != "stopped" {
            job.log("QMP quit didn't take — terminating the qemu process")
                .await?;
            if !self.host.terminate(name).await {
                return Err(cerr(core::CoreError::internal(format!(
                    "VM {name:?} is still {state} after a forced quit — state kept, retry destroy"
                ))));
            }
        }

        let dir = self.host.vm_dir(name);
        if dir.exists() {
            tokio::fs::remove_dir_all(&dir).await.map_err(|e| {
                cerr(core::CoreError::internal(format!(
                    "remove {}: {e}",
                    dir.display()
                )))
            })?;
        }
        self.host.delete_record(ctx, name).await.map_err(cerr)?;
        job.log("removed VM state and record").await?;
        Ok(json!({ "name": name, "destroyed": true }))
    }
}

//! [`PluginJobHandler`] — a durable [`JobHandler`] that re-enters a wasm
//! plugin inside a job.
//!
//! `job_submit` builds one of these per submission; the runner calls
//! [`JobHandler::run`] on the job's task, which invokes the plugin's
//! capability with `in_job` services bound to the live [`JobRun`] — so the
//! guest's `job_checkpoint`/`log` host calls park on the approval gate and
//! write to the durable job log exactly like a native handler's.
//!
//! The gated steps come from the guest's own manifest
//! (`PluginCapabilityDecl::gated_steps`), captured at submit time: the
//! approval gate is data the plugin declared, not anything the host
//! guesses.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{CallCtx, CapabilityError, JobHandler, JobRun};
use serde_json::Value;

use crate::host::{GuestCtx, PluginHost};
use crate::services::PlatformServices;

/// Durable job whose work is one `remotease_invoke` on the submitting
/// plugin.
pub struct PluginJobHandler {
    host: Arc<PluginHost>,
    /// Per-plugin services; `run` rebinds them to the job's actor and the
    /// live [`JobRun`] the runner placed on `ctx.in_job`.
    services: PlatformServices,
    plugin_id: String,
    capability: String,
    input: Value,
    /// Manifest-declared approval gates — [`JobHandler::destructive_steps`].
    gated_steps: Vec<String>,
}

impl PluginJobHandler {
    pub fn new(
        host: Arc<PluginHost>,
        services: PlatformServices,
        plugin_id: String,
        capability: String,
        input: Value,
        gated_steps: Vec<String>,
    ) -> Self {
        Self {
            host,
            services,
            plugin_id,
            capability,
            input,
            gated_steps,
        }
    }
}

#[async_trait]
impl JobHandler for PluginJobHandler {
    fn destructive_steps(&self) -> Vec<String> {
        self.gated_steps.clone()
    }

    async fn run(&self, ctx: &CallCtx, _job: &dyn JobRun) -> Result<Value, CapabilityError> {
        // `ctx.in_job` is the runner-produced handle to *this* run; binding
        // it routes the guest's `job_checkpoint`/`log` to the real job.
        // A runner that never set it degrades fail-closed: the guest sees
        // `in_job: false` and checkpoints error instead of silently
        // passing.
        let job = ctx.in_job.clone();
        let services = self.services.bind(ctx.actor.clone(), job.clone());
        self.host
            .invoke(
                &self.plugin_id,
                &self.capability,
                self.input.clone(),
                GuestCtx {
                    services,
                    in_job: job.is_some(),
                },
            )
            .await
    }
}

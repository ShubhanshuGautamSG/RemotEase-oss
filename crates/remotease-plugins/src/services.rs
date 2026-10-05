//! [`PlatformServices`] — the `GuestServices` impl that bridges the
//! `remotease.*` host functions into real platform services.
//!
//! Authorization rules (spec §5, M2 global constraints):
//! - `cap_call` only reaches capabilities the plugin declared in its
//!   manifest's `required_caps`; anything else is `PermissionDenied`.
//! - Every capability call goes back through [`Registry::invoke`] with the
//!   *caller's* actor — a plugin is an implementation detail, never an
//!   actor, so nested calls are audited to whoever invoked the outermost
//!   capability.
//! - `kv_*` is scoped to `plugin:<plugin_id>` in the app_kv store; a plugin
//!   cannot name another app's namespace.
//! - `job_checkpoint` routes to the bound [`JobRun`] when the invoke runs
//!   inside a durable job, and errors otherwise.
//!
//! One `PlatformServices` template exists per loaded plugin (it carries the
//! manifest's `required_caps`); [`PlatformServices::bind`] produces the
//! per-invocation view that captures the caller's actor and job context.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use remotease_inventory::{AppKv, Inventory};
use remotease_plugin_abi::{HostCallRequest, PluginManifest};
use remotease_registry::{
    Actor, CapabilityError, JobMeta, JobRun, JobsHandle, Registry, input_hash,
};
use serde_json::Value;

use crate::host::{GuestServices, PluginHost};
use crate::job::PluginJobHandler;

/// Durable jobs one plugin may keep in flight (`queued`/`running`/
/// `awaiting`) at once. `job_submit` is the only host fn that creates
/// unbounded durable state — each submission spawns a fresh wasm invoke
/// and a runner task — so it is rate-limited per plugin.
const MAX_ACTIVE_PLUGIN_JOBS: usize = 32;

/// The platform-side implementation of [`GuestServices`]: the only outward
/// door a plugin has.
#[derive(Clone)]
pub struct PlatformServices {
    registry: Registry,
    inventory: Inventory,
    /// The owning plugin's manifest: `required_caps` is the `cap_call`
    /// allowlist and `capabilities[*].gated_steps` the approval gates for
    /// jobs it submits.
    manifest: PluginManifest,
    /// The wasm host — a `job_submit` handler re-invokes the plugin through
    /// it inside the job.
    host: Arc<PluginHost>,
    /// The durable runner `job_submit` submits to.
    jobs: Arc<dyn JobsHandle>,
    /// Capability names the owning plugin declared in `required_caps`.
    required_caps: HashSet<String>,
    /// The real caller's actor — bound per invocation by [`Self::bind`].
    actor: Actor,
    /// The durable job this invocation runs inside, when there is one.
    job: Option<Arc<dyn JobRun>>,
}

impl PlatformServices {
    /// The per-plugin services template. `manifest` supplies the
    /// `cap_call` allowlist (`required_caps`) and each capability's gated
    /// steps; `host` and `jobs` back `job_submit`. Call [`Self::bind`]
    /// before handing it to [`PluginHost`](crate::PluginHost)'s `GuestCtx`.
    pub fn new(
        registry: Registry,
        inventory: Inventory,
        manifest: PluginManifest,
        host: Arc<PluginHost>,
        jobs: Arc<dyn JobsHandle>,
    ) -> Self {
        Self {
            registry,
            inventory,
            required_caps: manifest.required_caps.iter().cloned().collect(),
            manifest,
            host,
            jobs,
            actor: Actor::Human,
            job: None,
        }
    }

    /// The per-invocation services: same platform handles and allowlist,
    /// plus the caller's actor (so nested `cap_call`s audit to the real
    /// identity) and the job the invoke runs inside (so `job_checkpoint`
    /// and `log` can reach it).
    pub fn bind(&self, actor: Actor, job: Option<Arc<dyn JobRun>>) -> Arc<Self> {
        Arc::new(Self {
            actor,
            job,
            ..self.clone()
        })
    }

    /// The plugin's private kv namespace in the app store.
    fn kv(&self, plugin_id: &str) -> AppKv {
        self.inventory.kv(&format!("plugin:{plugin_id}"))
    }
}

#[async_trait]
impl GuestServices for PlatformServices {
    async fn cap_call(
        &self,
        plugin_id: &str,
        req: HostCallRequest,
    ) -> Result<Value, CapabilityError> {
        if !self.required_caps.contains(&req.capability) {
            return Err(CapabilityError::PermissionDenied(format!(
                "plugin {plugin_id} did not declare capability {}",
                req.capability
            )));
        }
        // Carry the bound job scope: a `cap_call` made while the guest runs
        // inside a durable job inherits it, so job-scoped caps (e.g.
        // `provider.create`) accept the call and refuse everywhere else.
        self.registry
            .invoke_scoped(
                self.actor.clone(),
                self.job.clone(),
                &req.capability,
                req.input,
            )
            .await
    }

    async fn kv_get(&self, plugin_id: &str, key: &str) -> Result<Option<Value>, CapabilityError> {
        self.kv(plugin_id)
            .get::<Value>(key)
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))
    }

    async fn kv_set(
        &self,
        plugin_id: &str,
        key: &str,
        value: Value,
    ) -> Result<(), CapabilityError> {
        self.kv(plugin_id)
            .set(key, value)
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))
    }

    async fn kv_delete(&self, plugin_id: &str, key: &str) -> Result<(), CapabilityError> {
        self.kv(plugin_id)
            .delete(key)
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))
    }

    async fn log(&self, plugin_id: &str, line: &str) {
        tracing::info!(plugin = plugin_id, "{line}");
        if let Some(job) = &self.job
            && let Err(e) = job.log(line).await
        {
            tracing::warn!(plugin = plugin_id, "job log write failed: {e}");
        }
    }

    async fn job_checkpoint(&self, _plugin_id: &str, step: &str) -> Result<(), CapabilityError> {
        match &self.job {
            Some(job) => job.checkpoint(step).await,
            None => Err(CapabilityError::Internal("not in a job".to_string())),
        }
    }

    async fn job_submit(
        &self,
        plugin_id: &str,
        capability: &str,
        input: Value,
        requires_approval: bool,
    ) -> Result<i64, CapabilityError> {
        // Only the plugin's own declared capabilities may run as its jobs:
        // a name it never provided fails fast instead of parking a doomed
        // row on the jobs table.
        let decl = self
            .manifest
            .capabilities
            .iter()
            .find(|c| c.name == capability)
            .ok_or_else(|| {
                CapabilityError::NotFound(format!("{plugin_id} has no capability {capability}"))
            })?;
        let gated = decl.gated_steps.clone().unwrap_or_default();
        let active = self
            .jobs
            .active_jobs(
                &self
                    .manifest
                    .capabilities
                    .iter()
                    .map(|c| c.name.clone())
                    .collect::<Vec<_>>(),
            )
            .await?;
        if active >= MAX_ACTIVE_PLUGIN_JOBS {
            return Err(CapabilityError::PermissionDenied(format!(
                "plugin {plugin_id} already has {active} jobs in flight"
            )));
        }
        let handler = Arc::new(PluginJobHandler::new(
            Arc::clone(&self.host),
            self.clone(),
            plugin_id.to_string(),
            capability.to_string(),
            input.clone(),
            gated.clone(),
        ));
        self.jobs
            .submit(
                handler,
                JobMeta {
                    capability: capability.to_string(),
                    input_hash: input_hash(&input),
                    actor: self.actor.clone(),
                    // A capability that declares gated steps always runs
                    // approval-gated — the submitter's flag may only ADD
                    // gating, never drop the manifest's own gates.
                    requires_approval: requires_approval || !gated.is_empty(),
                },
            )
            .await
    }
}

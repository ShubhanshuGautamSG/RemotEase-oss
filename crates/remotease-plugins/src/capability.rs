//! [`PluginCapability`] — the adapter that makes a plugin-provided
//! capability indistinguishable from a native one in the registry.
//!
//! Each adapter wraps one `PluginCapabilityDecl` from a loaded plugin's
//! manifest. `name`/`flags`/`schema` answer straight from the declaration;
//! `call` forwards into [`PluginHost::invoke`], capturing the caller's
//! `ctx.actor` and `ctx.in_job` into the per-invocation [`PlatformServices`]
//! — a plugin is never an actor, so nested `cap_call`s keep the real
//! caller's identity all the way to audit.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_plugin_abi::PluginCapabilityDecl;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::Value;

use crate::host::{GuestCtx, PluginHandle, PluginHost};
use crate::services::PlatformServices;

/// A registry [`Capability`] backed by a guest capability export. One per
/// entry in the plugin manifest's `capabilities` list; register all of them
/// so callers (UI, MCP, other plugins) see plugin caps beside native ones.
pub struct PluginCapability {
    plugin_id: String,
    decl: PluginCapabilityDecl,
    /// `decl.name` leaked to satisfy `Capability::name`'s `'static`
    /// signature. Capabilities live for the process lifetime, so the one
    /// allocation per registered name is never reclaimed — same cost as a
    /// `&'static str` literal.
    name: &'static str,
    host: Arc<PluginHost>,
    /// Per-plugin services template; `call` rebinds it with the caller's
    /// actor and job context on every invoke.
    services: Arc<PlatformServices>,
}

impl PluginCapability {
    /// Wrap one declared capability of `handle`'s plugin.
    pub fn new(
        handle: &PluginHandle,
        decl: PluginCapabilityDecl,
        host: Arc<PluginHost>,
        services: Arc<PlatformServices>,
    ) -> Self {
        Self {
            plugin_id: handle.id.clone(),
            name: Box::leak(decl.name.clone().into_boxed_str()),
            decl,
            host,
            services,
        }
    }

    /// One adapter per declared capability in `handle`'s manifest — the
    /// registration-ready set for a freshly loaded plugin.
    pub fn adapters(
        handle: &PluginHandle,
        host: &Arc<PluginHost>,
        services: &Arc<PlatformServices>,
    ) -> Vec<Arc<dyn Capability>> {
        handle
            .manifest
            .capabilities
            .iter()
            .map(|decl| {
                Arc::new(Self::new(
                    handle,
                    decl.clone(),
                    Arc::clone(host),
                    Arc::clone(services),
                )) as Arc<dyn Capability>
            })
            .collect()
    }
}

#[async_trait]
impl Capability for PluginCapability {
    fn name(&self) -> &'static str {
        self.name
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: self.decl.schema.input.clone(),
            output: self.decl.schema.output.clone(),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: self.decl.flags.destructive,
            human_only: self.decl.flags.human_only,
            long_running: self.decl.flags.long_running,
        }
    }

    fn plugin_id(&self) -> Option<&str> {
        Some(self.plugin_id.as_str())
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let services = self.services.bind(ctx.actor.clone(), ctx.in_job.clone());
        self.host
            .invoke(
                &self.plugin_id,
                self.name,
                input,
                GuestCtx {
                    services,
                    in_job: ctx.in_job.is_some(),
                },
            )
            .await
    }
}

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use remotease_inventory::Inventory;
use remotease_secrets::SecretStore;
use serde_json::Value;

use crate::audit;
use crate::capability::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityMeta, JobRun, JobsHandle,
};
use crate::ratelimit::RateLimiter;
use crate::telemetry::Telemetry;

/// The capability spine. Cheap to clone — clones share registered
/// capabilities and the underlying services.
///
/// `invoke` is the only door: every call, from the web UI (human actor), the
/// MCP server (agent actor), or a future Wasm host function, goes through
/// lookup → actor check → schema validation → capability → audit.
pub struct Registry {
    caps: Arc<RwLock<BTreeMap<String, Arc<dyn Capability>>>>,
    inventory: Inventory,
    secrets: Arc<SecretStore>,
    jobs: Arc<dyn JobsHandle>,
    rate_limiter: Option<Arc<RateLimiter>>,
    telemetry: Option<Arc<dyn Telemetry>>,
}

impl Clone for Registry {
    fn clone(&self) -> Self {
        Self {
            caps: Arc::clone(&self.caps),
            inventory: self.inventory.clone(),
            secrets: Arc::clone(&self.secrets),
            jobs: Arc::clone(&self.jobs),
            rate_limiter: self.rate_limiter.clone(),
            telemetry: self.telemetry.clone(),
        }
    }
}

impl Registry {
    /// The inventory the registry audits into: the web layer reads
    /// passkeys from it to gate approvals.
    pub fn inventory(&self) -> &Inventory {
        &self.inventory
    }

    pub fn new(inventory: Inventory, secrets: Arc<SecretStore>, jobs: Arc<dyn JobsHandle>) -> Self {
        Self {
            caps: Arc::new(RwLock::new(BTreeMap::new())),
            inventory,
            secrets,
            jobs,
            rate_limiter: None,
            telemetry: None,
        }
    }

    /// Attach a rate limiter consulted on every invoke (builder-style,
    /// like `AppState::with_*`). `None` — the default — leaves calls
    /// unbounded, which only tests and explicit config opt-outs want.
    pub fn with_rate_limit(mut self, limiter: Option<RateLimiter>) -> Self {
        self.rate_limiter = limiter.map(Arc::new);
        self
    }

    /// Attach an opt-in local telemetry sink consulted on every invoke
    /// (builder-style, like [`Self::with_rate_limit`]). `None` — the
    /// default — emits nothing. Only errors are reported, as
    /// `capability_error{capability,code}`: names and codes, never
    /// payloads.
    pub fn with_telemetry(mut self, telemetry: Option<Arc<dyn Telemetry>>) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// Register a capability under its [`Capability::name`]. A duplicate name
    /// replaces the previous registration.
    pub fn register(&self, cap: Arc<dyn Capability>) {
        self.caps
            .write()
            .expect("registry lock poisoned")
            .insert(cap.name().to_string(), cap);
    }

    /// Remove every capability registered by plugin `plugin_id` — the
    /// without-restart half of `plugin.revoke`. Returns the count removed.
    /// Only adapter registrations tagged with that plugin id are touched;
    /// a native capability that happens to share a name is left alone.
    pub fn unregister_by_plugin(&self, plugin_id: &str) -> usize {
        let mut caps = self.caps.write().expect("registry lock poisoned");
        let names: Vec<String> = caps
            .iter()
            .filter(|(_, cap)| cap.plugin_id() == Some(plugin_id))
            .map(|(name, _)| name.clone())
            .collect();
        for name in &names {
            caps.remove(name);
        }
        names.len()
    }

    /// Capabilities visible to `actor`. Agents never see `human_only` caps.
    pub fn list(&self, actor: &Actor) -> Vec<CapabilityMeta> {
        self.caps
            .read()
            .expect("registry lock poisoned")
            .values()
            .filter(|cap| !(actor.is_agent() && cap.flags().human_only))
            .map(|cap| CapabilityMeta {
                name: cap.name().to_string(),
                flags: cap.flags(),
                schema: cap.schema(),
            })
            .collect()
    }

    /// Invoke `name` on behalf of `actor` with JSON `input`.
    ///
    /// Every call — succeeded, denied, invalid, or unknown — appends exactly
    /// one audit row recording the actor, capability name, hashed input, and
    /// outcome code.
    pub async fn invoke(
        &self,
        actor: Actor,
        name: &str,
        input: Value,
    ) -> Result<Value, CapabilityError> {
        self.invoke_scoped(actor, None, name, input).await
    }

    /// Invoke with an explicit job scope. Top-level callers use
    /// [`Self::invoke`] (`in_job: None`); job handlers and the plugin job
    /// bridge pass the live [`JobRun`] so nested capability calls inherit
    /// the enclosing approval-gated run — required by caps that may only
    /// execute inside a job (e.g. `provider.create`/`provider.delete`).
    pub async fn invoke_scoped(
        &self,
        actor: Actor,
        in_job: Option<Arc<dyn JobRun>>,
        name: &str,
        input: Value,
    ) -> Result<Value, CapabilityError> {
        let mut result = self.dispatch(&actor, in_job, name, input.clone()).await;
        if let Err(e) = audit::record(&self.inventory, &actor, name, &input, &result).await {
            tracing::error!(
                capability = name,
                "audit write failed: {e} — privileged call went unaudited"
            );
            if result.is_ok() {
                result = Err(CapabilityError::Internal("audit write failed".to_string()));
            }
        }
        // Opt-in local telemetry (docs/telemetry.md): errors only, and
        // only the name + outcome code — never the input or the message,
        // which could carry material. The name is caller-supplied text
        // until the lookup succeeds: a NotFound from a *failed lookup*
        // means it is arbitrary (IPs, hostnames — anything), so only
        // registered names are recorded. A registered capability's own
        // NotFound (missing resource) still identifies it.
        if let (Some(sink), Err(err)) = (&self.telemetry, &result) {
            let mut fields = serde_json::json!({"code": err.code()});
            let unregistered = matches!(err, CapabilityError::NotFound(_))
                && !self
                    .caps
                    .read()
                    .expect("registry lock poisoned")
                    .contains_key(name);
            if !unregistered {
                fields["capability"] = Value::from(name);
            }
            sink.emit("capability_error", fields).await;
        }
        result
    }

    /// Invoke a nested capability from `parent`'s call: inherits the
    /// parent's actor and job scope.
    pub async fn invoke_nested(
        &self,
        parent: &CallCtx,
        name: &str,
        input: Value,
    ) -> Result<Value, CapabilityError> {
        self.invoke_scoped(parent.actor.clone(), parent.in_job.clone(), name, input)
            .await
    }

    async fn dispatch(
        &self,
        actor: &Actor,
        in_job: Option<Arc<dyn JobRun>>,
        name: &str,
        input: Value,
    ) -> Result<Value, CapabilityError> {
        let cap = {
            self.caps
                .read()
                .expect("registry lock poisoned")
                .get(name)
                .cloned()
        };
        let Some(cap) = cap else {
            // Unknown names share one bucket per actor, so a runaway agent
            // inventing tool names can't write unbounded audit rows.
            if let Some(limiter) = &self.rate_limiter
                && let Err(retry_after_ms) = limiter.check(&actor.to_string(), "<unregistered>")
            {
                return Err(CapabilityError::RateLimited { retry_after_ms });
            }
            return Err(CapabilityError::NotFound(name.to_string()));
        };

        // The bucket key can only be a real capability name (lookup ran
        // first) and denial here is cheaper than the schema compile +
        // capability work it guards. Rate-limited calls still audit as
        // `error:rate_limited`.
        if let Some(limiter) = &self.rate_limiter
            && let Err(retry_after_ms) = limiter.check(&actor.to_string(), name)
        {
            return Err(CapabilityError::RateLimited { retry_after_ms });
        }

        if cap.flags().human_only && actor.is_agent() {
            return Err(CapabilityError::PermissionDenied(format!(
                "{name} is human-only"
            )));
        }

        validate_input(name, &cap.schema().input, &input)?;

        let ctx = CallCtx {
            actor: actor.clone(),
            registry: self.clone(),
            inventory: self.inventory.clone(),
            secrets: Arc::clone(&self.secrets),
            jobs: Arc::clone(&self.jobs),
            in_job,
        };
        // A buggy capability must not unwind through the web handler or MCP
        // session and skip its audit row: surface it as an internal error.
        use futures_util::FutureExt as _;
        match std::panic::AssertUnwindSafe(cap.call(&ctx, input))
            .catch_unwind()
            .await
        {
            Ok(result) => result,
            Err(_) => {
                tracing::error!(capability = name, "capability panicked");
                Err(CapabilityError::Internal(format!("{name} panicked")))
            }
        }
    }
}

fn validate_input(name: &str, schema: &Value, input: &Value) -> Result<(), CapabilityError> {
    let validator = jsonschema::validator_for(schema).map_err(|e| {
        CapabilityError::Internal(format!("{name} has an invalid input schema: {e}"))
    })?;
    if let Err(err) = validator.validate(input) {
        return Err(CapabilityError::InvalidInput(format!("{name}: {err}")));
    }
    Ok(())
}

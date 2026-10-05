use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use remotease_inventory::Inventory;
use remotease_secrets::SecretStore;
use serde_json::Value;

use crate::audit;
use crate::capability::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityMeta, JobRun, JobsHandle,
};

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
}

impl Clone for Registry {
    fn clone(&self) -> Self {
        Self {
            caps: Arc::clone(&self.caps),
            inventory: self.inventory.clone(),
            secrets: Arc::clone(&self.secrets),
            jobs: Arc::clone(&self.jobs),
        }
    }
}

impl Registry {
    pub fn new(inventory: Inventory, secrets: Arc<SecretStore>, jobs: Arc<dyn JobsHandle>) -> Self {
        Self {
            caps: Arc::new(RwLock::new(BTreeMap::new())),
            inventory,
            secrets,
            jobs,
        }
    }

    /// Register a capability under its [`Capability::name`]. A duplicate name
    /// replaces the previous registration.
    pub fn register(&self, cap: Arc<dyn Capability>) {
        self.caps
            .write()
            .expect("registry lock poisoned")
            .insert(cap.name().to_string(), cap);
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
        let result = self.dispatch(&actor, in_job, name, input.clone()).await;
        if let Err(e) = audit::record(&self.inventory, &actor, name, &input, &result).await {
            tracing::error!(
                capability = name,
                "audit write failed: {e} — privileged call went unaudited"
            );
            if result.is_ok() {
                return Err(CapabilityError::Internal("audit write failed".to_string()));
            }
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
        }
        .ok_or_else(|| CapabilityError::NotFound(name.to_string()))?;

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
        cap.call(&ctx, input).await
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

//! `plugin.*` — the trust surface for Wasm plugins: list installed
//! plugins with their consent state, grant consent to a plugin's
//! `required_caps`, and revoke it (without a restart).
//!
//! The capabilities are thin wire adapters over a
//! [`PluginAdminBackend`]; `remotease-core` implements that trait on its
//! plugin manager, which owns the wasmtime host and the consent store.
//! Keeping the backend behind a trait — the same boundary pattern as
//! `JobsHandle`/`GuestServices` — keeps wasmtime out of this crate.
//!
//! Consent rules (M8):
//! - `plugin.consent` is `human_only` — an agent must not grant itself
//!   capabilities.
//! - `plugin.revoke` is callable by both actors and takes effect
//!   immediately: the plugin's capability adapters leave the registry.
//! - Consent is keyed on `(plugin_id, wasm_sha256)` — changed bytes mean
//!   a new decision, so re-consent after an upgrade is expected, not an
//!   edge case.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde::Serialize;
use serde_json::{Value, json};

/// Capability names the `plugin.*` surface registers (this module's
/// trust surface plus `plugin_registry`'s distribution surface) —
/// `plugins install` treats them as reserved so a plugin can never
/// declare (and shadow) any of them.
pub const CAP_NAMES: &[&str] = &[
    "plugin.list",
    "plugin.consent",
    "plugin.revoke",
    "plugin.publishers",
    "plugin.index",
    "plugin.install",
    "plugin.update",
    "plugin.outdated",
];

/// One plugin's state as `plugin.list` reports it — the same shape the
/// web API's `PluginInfo` carries.
#[derive(Debug, Clone, Serialize)]
pub struct PluginAdminEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    /// Digest of the `.wasm` bytes the reported manifest came from —
    /// the handle `plugin.consent` callers pass back to bind their
    /// approval to the bytes they reviewed.
    pub wasm_sha256: String,
    /// Capability names the plugin provides.
    pub capabilities: Vec<String>,
    /// Capability names the plugin may reach through `cap_call`.
    pub required_caps: Vec<String>,
    /// A consent row matching `(id, current wasm sha256)` exists.
    pub consented: bool,
    /// The trusted publisher a `.wasm.sig` sidecar verified against —
    /// author identity only, never a permission. `None` when unsigned
    /// or signature-invalid.
    pub verified_publisher: Option<String>,
    /// A `.wasm.sig` exists but fails verification — the plugin is
    /// denied like a tombstone until re-installed or unsigned.
    pub signature_invalid: bool,
    /// Non-empty `required_caps` with no matching consent — manifest
    /// evaluated, never activated.
    pub awaiting_consent: bool,
}

/// The plugin-lifecycle operations the `plugin.*` capabilities drive.
/// Implemented by `remotease-core`'s plugin manager.
#[async_trait]
pub trait PluginAdminBackend: Send + Sync {
    /// Every plugin discovered under the plugins dir — activated and
    /// awaiting alike. The implementation may rescan the directory so
    /// plugins installed while running appear without a restart.
    async fn plugins(&self) -> Vec<PluginAdminEntry>;

    /// Record consent for `plugin_id` (keyed on its current wasm bytes)
    /// and activate it. `granted_by` is the calling actor's string.
    /// `expected_sha`, when given, is the digest the approver reviewed
    /// (a `plugin.list` row's `wasm_sha256`): a file that changed since
    /// then must be refused so consent can never cover bytes nobody
    /// looked at.
    async fn consent(
        &self,
        plugin_id: &str,
        granted_by: &str,
        expected_sha: Option<&str>,
    ) -> Result<PluginAdminEntry, CapabilityError>;

    /// Drop `plugin_id`'s consent and deactivate it without a restart.
    /// `revoked_by` is the calling actor's string, recorded on the
    /// durable tombstone the gate reads as deny until a fresh grant.
    async fn revoke(&self, plugin_id: &str, revoked_by: &str) -> Result<(), CapabilityError>;
}

/// `plugin.list{}` → `{plugins: [...]}` — installed plugins with their
/// `required_caps` and consent state, awaiting and active alike.
pub struct PluginListCapability {
    admin: Arc<dyn PluginAdminBackend>,
}

#[async_trait]
impl Capability for PluginListCapability {
    fn name(&self) -> &'static str {
        "plugin.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({ "type": "object", "additionalProperties": false }),
            output: json!({
                "type": "object",
                "properties": { "plugins": { "type": "array" } },
                "required": ["plugins"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({ "plugins": self.admin.plugins().await }))
    }
}

/// `plugin.consent{plugin_id}` → `{granted: true}` — approve the plugin's
/// current `required_caps` for its current wasm bytes and activate it.
/// `human_only`: an agent must not grant itself capabilities.
pub struct PluginConsentCapability {
    admin: Arc<dyn PluginAdminBackend>,
}

#[async_trait]
impl Capability for PluginConsentCapability {
    fn name(&self) -> &'static str {
        "plugin.consent"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "plugin_id": { "type": "string" },
                    // The sha256 of the bytes the caller reviewed — binds
                    // the grant to what was displayed, so a file swapped
                    // after listing cannot ride this approval.
                    "wasm_sha256": { "type": "string" }
                },
                "required": ["plugin_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "granted": { "type": "boolean" } },
                "required": ["granted"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            human_only: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let plugin_id = input["plugin_id"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("plugin_id must be a string".into()))?;
        let expected_sha = input["wasm_sha256"].as_str().map(str::to_owned);
        self.admin
            .consent(plugin_id, &ctx.actor.to_string(), expected_sha.as_deref())
            .await?;
        Ok(json!({ "granted": true }))
    }
}

/// `plugin.revoke{plugin_id}` → `{revoked: true}` — drop consent and
/// deactivate the plugin without a restart. Callable by both actors:
/// revocation can only shrink a plugin's reach.
pub struct PluginRevokeCapability {
    admin: Arc<dyn PluginAdminBackend>,
}

#[async_trait]
impl Capability for PluginRevokeCapability {
    fn name(&self) -> &'static str {
        "plugin.revoke"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "plugin_id": { "type": "string" } },
                "required": ["plugin_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "revoked": { "type": "boolean" } },
                "required": ["revoked"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let plugin_id = input["plugin_id"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("plugin_id must be a string".into()))?;
        self.admin.revoke(plugin_id, &ctx.actor.to_string()).await?;
        Ok(json!({ "revoked": true }))
    }
}

/// `plugin.publishers{}` → `{publishers: [...]}` — the locally trusted
/// publisher keys, the same rows `remotease plugins trust list` prints.
/// A plain read carrying only public material (a pubkey is the
/// verifying half, never secret) so the Plugins page can mark a catalog
/// entry's claimed publisher trusted/untrusted BEFORE anything
/// installs — the signature itself still verifies only on the scanned
/// bytes.
pub struct PluginPublishersCapability {
    publishers: remotease_inventory::PublisherStore,
}

#[async_trait]
impl Capability for PluginPublishersCapability {
    fn name(&self) -> &'static str {
        "plugin.publishers"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({ "type": "object", "additionalProperties": false }),
            output: json!({
                "type": "object",
                "properties": { "publishers": { "type": "array" } },
                "required": ["publishers"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let publishers = self
            .publishers
            .list()
            .await
            .map_err(|e| CapabilityError::Internal(format!("list publishers: {e}")))?;
        Ok(json!({ "publishers": publishers }))
    }
}

/// `plugin.publishers` bound to the inventory publisher store —
/// register alongside [`capabilities`] before plugins load.
pub fn publishers_capability(
    publishers: remotease_inventory::PublisherStore,
) -> Arc<dyn Capability> {
    Arc::new(PluginPublishersCapability { publishers })
}

/// The `plugin.*` capability set bound to `admin` — register all three
/// before plugins load so no plugin may shadow the trust surface.
pub fn capabilities(admin: Arc<dyn PluginAdminBackend>) -> Vec<Arc<dyn Capability>> {
    vec![
        Arc::new(PluginListCapability {
            admin: Arc::clone(&admin),
        }),
        Arc::new(PluginConsentCapability {
            admin: Arc::clone(&admin),
        }),
        Arc::new(PluginRevokeCapability { admin }),
    ]
}

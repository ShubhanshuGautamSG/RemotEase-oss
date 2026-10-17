//! VPS provider adapter catalog for the Remotease marketplace (M3).
//!
//! This crate is the only place provider HTTP lives. Guests have no network:
//! a plugin reaches provider APIs exclusively through `provider.*`
//! capabilities, which run the adapters here on the host. Provider tokens
//! enter via `provider.link` → `secrets.put` (`token:*` ref) and are resolved
//! host-side into [`LinkedToken`] inside `provider.*` caps — the material is
//! never logged, returned, or written to audit/inventory rows.
//!
//! Oracle Cloud (`oracle`) is the odd one out: it signs requests with an RSA
//! key instead of sending a bearer token, so its "token" is the pasted OCI
//! config + private key (see `oracle`).
//!
//! Adapters are tested against recorded fixtures and [`mock::MockAdapter`];
//! nothing here ever calls a live provider API from a test.

pub mod catalog;
pub mod digitalocean;
pub mod hetzner;
mod http;
pub mod linode;
pub mod oracle;
mod registry;
mod types;
pub mod vultr;

#[cfg(feature = "test-support")]
pub mod mock;

pub use digitalocean::DigitalOceanAdapter;
pub use hetzner::HetznerAdapter;
pub use http::{HttpClient, check};
pub use linode::LinodeAdapter;
pub use oracle::OracleAdapter;
pub use registry::{AdapterMeta, AdapterRegistry};
pub use types::{
    CreateSpec, CreatedServer, LinkedToken, PreflightItem, ProviderError, ProviderPlan,
    ProviderRegion, ServerStatus,
};
pub use vultr::VultrAdapter;

/// One VPS provider. Implementations must be cheap to hold behind `Arc`
/// (all state lives in the args, the `HttpClient`, and the registry).
///
/// Every async method takes the shared [`HttpClient`] and the resolved
/// [`LinkedToken`]; the token must be used only to authenticate the request
/// and must never appear in returned errors, logs, or stored rows.
#[async_trait::async_trait]
pub trait ProviderAdapter: Send + Sync {
    /// Stable machine id (`"digitalocean"`, `"hetzner"`, `"vultr"`).
    fn id(&self) -> &'static str;
    /// Human display name.
    fn name(&self) -> &'static str;
    /// The bundled curated catalog rows — always available, even offline.
    fn curated_plans(&self) -> Vec<ProviderPlan>;
    /// Regions the adapter can provision into.
    fn regions(&self) -> Vec<ProviderRegion>;

    /// Unix-second timestamp the bundled curated catalog was last
    /// verified against the provider's published prices — the
    /// `verified_at` field of `catalog/<id>.json`. `None` means the
    /// catalog carries no stamp, so its rows report `stale`.
    fn catalog_verified_at(&self) -> Option<i64> {
        None
    }

    /// Verify `token` against the provider API. Called once by
    /// `provider.link` before the token_ref is stored.
    ///
    /// READ-ONLY: one GET to the provider's account/profile endpoint —
    /// it must never create, modify, or enumerate billable resources.
    /// [`ProviderError::Unauthorized`] means the provider rejected the
    /// token outright; any other error leaves the token unproven.
    async fn check_token(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<(), ProviderError>;

    /// Read-only readiness report for the provider setup — what a first
    /// order would need. Never creates or changes anything. The default
    /// just proves the token; adapters with more to verify override it.
    /// Individual problems are `ok: false` items, not errors, so one
    /// failing check never hides the others.
    async fn preflight(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<Vec<PreflightItem>, ProviderError> {
        Ok(vec![match self.check_token(http, token).await {
            Ok(()) => PreflightItem::new("Credentials", true, "accepted by the provider"),
            Err(e) => PreflightItem::new("Credentials", false, e.to_string()),
        }])
    }

    /// Live plan list for `provider.sync`. Result rows replace the provider's
    /// `live` rows in `market_plans`; curated rows are never touched here.
    async fn fetch_plans(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<Vec<ProviderPlan>, ProviderError>;

    /// Create a server. Uploads/ensures the SSH key as needed. This spends
    /// real money — the caller (`provider.create`) is flagged destructive and
    /// only runs inside an approval-gated job.
    async fn create(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        spec: &CreateSpec,
    ) -> Result<CreatedServer, ProviderError>;

    /// Poll server provisioning state.
    async fn status(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<ServerStatus, ProviderError>;

    /// Destroy a server. Destructive — flagged on `provider.delete`.
    async fn delete(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<(), ProviderError>;
}

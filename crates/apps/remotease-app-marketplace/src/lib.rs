//! The `marketplace` app: two capabilities registered on the platform
//! spine — in-tree (native) or as a wasm32-wasip1 plugin
//! (`src/bin/market_plugin.rs`), interface unchanged either way.
//!
//! Registered capabilities (spec §12 milestone M3):
//! - `market.search` — the cached provider plan catalog filtered by
//!   provider/region/specs/price, sorted cheapest-first. Reads
//!   `market_plans` exclusively through the `provider.plans` primitive.
//! - `market.provision` — a durable, approval-gated job: gate at
//!   `create`, then `secrets.new_key` → `provider.create` →
//!   `provider.wait` → `inventory.vps.add` (key-only, `ssh_user: root`)
//!   → best-effort `ssh.probe` → `set_status`. A failure after the order
//!   logs the provider server_id for manual `market.destroy` cleanup —
//!   the job never auto-deletes paid infrastructure.
//! - `market.destroy` — a durable, approval-gated job that calls
//!   `provider.delete` past its `destroy` checkpoint; the only path to
//!   provider-side teardown (the lifecycle cap itself is job-scoped).
//!
//! Neither side touches `Inventory`, `SecretStore`, or the adapters
//! directly: every platform access goes through the `provider.*`/
//! `secrets.*`/`inventory.vps.*`/`ssh.*` primitives on the registry —
//! `ctx.registry.invoke` natively, `cap_call` in the guest. [`core`]
//! holds the shared pure logic both shells run.

#[cfg(not(target_arch = "wasm32"))]
use remotease_registry::{Capability, Registry};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

pub mod core;

#[cfg(not(target_arch = "wasm32"))]
mod provision;
#[cfg(not(target_arch = "wasm32"))]
mod search;

#[cfg(not(target_arch = "wasm32"))]
pub use provision::{DestroyCapability, ProvisionCapability};
#[cfg(not(target_arch = "wasm32"))]
pub use search::SearchCapability;

/// The app's capabilities as values — `register` installs exactly these,
/// and callers that need the native name set (`plugins install`'s
/// reserved-name check) build it from the same source so the two can
/// never drift.
#[cfg(not(target_arch = "wasm32"))]
pub fn capabilities() -> Vec<Arc<dyn Capability>> {
    vec![
        Arc::new(SearchCapability),
        Arc::new(ProvisionCapability),
        Arc::new(DestroyCapability),
    ]
}

/// Register every capability this app provides on `registry` — the
/// in-tree path. `REMOTEASE_MARKET_AS_PLUGIN=1` in `remotease serve`
/// swaps this for loading `market_plugin.wasm`; the capability names,
/// schemas, flags, and outputs are identical either way.
#[cfg(not(target_arch = "wasm32"))]
pub fn register(registry: &Registry) {
    for cap in capabilities() {
        registry.register(cap);
    }
}

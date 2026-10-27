//! The `vps` app: five capabilities registered on the platform spine —
//! in-tree (native) or as a wasm32-wasip1 plugin (`src/bin/vps_plugin.rs`),
//! interface unchanged either way.
//!
//! Registered capabilities (spec §7.1 golden path):
//! - `vps.import` — bring a box under management with its root password
//!   (stored as an opaque ref), then probe it over SSH.
//! - `vps.probe` — re-probe reachability and refresh status, echoing the
//!   row's pinned host-key fingerprint.
//! - `vps.harden` — a durable, approval-gated job running the checksummed
//!   `ubuntu-harden` recipe: verify the new login from a second connection,
//!   then (with approval) lock out the old access path.
//! - `vps.profile.write` — emit an Include-ready ssh_config fragment and
//!   materialize the key file under `~/.remotease/keys/`.
//! - `vps.list` — inventory rows as opaque JSON for the UI and the agent.
//! - `vps.list_users` — real OS login users on a box (`getent passwd`),
//!   for an "as user" picker on install/terminal flows.
//!
//! Neither side touches `SshPool`, `Inventory`, `SecretStore`, or the
//! filesystem directly: every platform access goes through the
//! `ssh.*`/`secrets.*`/`inventory.vps.*`/`sys.*` primitives on the
//! registry — `ctx.registry.invoke` natively, `cap_call` in the guest.
//! [`core`] holds the shared pure logic both shells run.

#[cfg(not(target_arch = "wasm32"))]
use remotease_registry::{Capability, Registry};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

pub mod core;
pub mod recipe;

#[cfg(not(target_arch = "wasm32"))]
mod harden;
#[cfg(not(target_arch = "wasm32"))]
mod import;
#[cfg(not(target_arch = "wasm32"))]
mod list;
#[cfg(not(target_arch = "wasm32"))]
mod list_users;
#[cfg(not(target_arch = "wasm32"))]
mod profile;
#[cfg(not(target_arch = "wasm32"))]
mod user_credentials;

#[cfg(not(target_arch = "wasm32"))]
pub use harden::HardenCapability;
#[cfg(not(target_arch = "wasm32"))]
pub use import::{ImportCapability, ProbeCapability};
#[cfg(not(target_arch = "wasm32"))]
pub use list::ListCapability;
#[cfg(not(target_arch = "wasm32"))]
pub use list_users::ListUsersCapability;
#[cfg(not(target_arch = "wasm32"))]
pub use profile::ProfileWriteCapability;
#[cfg(not(target_arch = "wasm32"))]
pub use user_credentials::{
    UserCredentialsAddCapability, UserCredentialsListCapability, UserCredentialsRemoveCapability,
};

pub use recipe::{Recipe, RecipeError, RenderedStep, Step, Vars};

/// The app's capabilities as values — `register` installs exactly these,
/// and callers that need the native name set (`plugins install`'s
/// reserved-name check) build it from the same source so the two can
/// never drift.
#[cfg(not(target_arch = "wasm32"))]
pub fn capabilities() -> Vec<Arc<dyn Capability>> {
    vec![
        Arc::new(ListCapability),
        Arc::new(ListUsersCapability),
        Arc::new(HardenCapability),
        Arc::new(ImportCapability),
        Arc::new(ProbeCapability),
        Arc::new(ProfileWriteCapability),
        Arc::new(UserCredentialsAddCapability),
        Arc::new(UserCredentialsListCapability),
        Arc::new(UserCredentialsRemoveCapability),
    ]
}

/// Register every capability this app provides on `registry` — the
/// in-tree path. `REMOTEASE_VPS_AS_PLUGIN=1` in `remotease serve` swaps
/// this for loading `vps_plugin.wasm`; the capability names, schemas,
/// flags, and outputs are identical either way.
#[cfg(not(target_arch = "wasm32"))]
pub fn register(registry: &Registry) {
    for cap in capabilities() {
        registry.register(cap);
    }
}

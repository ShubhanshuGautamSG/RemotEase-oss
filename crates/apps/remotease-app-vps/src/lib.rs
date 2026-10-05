//! In-tree `vps` app: capabilities registered on the platform spine.
//!
//! Registered capabilities (spec §7.1 golden path):
//! - `vps.import` — bring a box under management with its root password
//!   (stored as an opaque ref), then probe it over SSH.
//! - `vps.probe` — refresh reachability status and the host-key pin.
//! - `vps.harden` — a durable, approval-gated job running the checksummed
//!   `ubuntu-harden` recipe: verify the new login from a second connection,
//!   then (with approval) lock out the old access path.
//! - `vps.profile.write` — emit an Include-ready ssh_config fragment and
//!   materialize the key file under `~/.remotease/keys/`.
//! - `vps.list` — inventory rows as opaque JSON for the UI and the agent.

use std::sync::Arc;

use remotease_registry::Registry;

pub mod harden;
pub mod import;
pub mod list;
pub mod profile;
pub mod recipe;

pub use harden::HardenCapability;
pub use import::{ImportCapability, ProbeCapability};
pub use list::ListCapability;
pub use profile::ProfileWriteCapability;
pub use recipe::{Recipe, RecipeError, RenderedStep, Step, Vars};

/// Register every capability this app provides on `registry`.
pub fn register(registry: &Registry) {
    registry.register(Arc::new(ListCapability));
    registry.register(Arc::new(HardenCapability));
    registry.register(Arc::new(ImportCapability));
    registry.register(Arc::new(ListCapability));
    registry.register(Arc::new(ProbeCapability));
    registry.register(Arc::new(ProfileWriteCapability::new()));
}

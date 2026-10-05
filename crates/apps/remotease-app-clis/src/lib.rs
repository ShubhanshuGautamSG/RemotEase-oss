//! The `clis` app: the agentic-CLI fleet manager — per-box
//! detect/install/upgrade/remove of the catalog's CLIs (claude-code,
//! codex, gemini-cli, aider), modelled on `dev`: registry-only in-tree
//! capabilities on the registry spine, and (Task 7) a wasm32-wasip1
//! guest driving the identical wire contract via `cap_call`.
//!
//! Registered capabilities (spec §12 milestone M5):
//! - `clis.list` — probe every catalog tool on a box (one `ssh.exec`
//!   running the generated composite probe) and persist the observed
//!   state row into `app_kv` scope `clis` via `inventory.clis.set`.
//! - `clis.install` / `clis.upgrade` — durable, long-running jobs:
//!   probe → run the generated script (managed node toolchain under
//!   `~/.remotease/node` when the box lacks one; aider goes through
//!   uv/pip, never node) → single-tool re-probe → merge the row. Not
//!   approval-gated: they install what the caller asked for.
//! - `clis.remove` — a durable, destructive job parked at the `remove`
//!   checkpoint before any remote `rm` runs; past the gate the guarded
//!   teardown runs, the tool is re-probed, and the row is rewritten to
//!   the observed state.
//!
//! Neither shell touches `Inventory`, `SecretStore`, or the filesystem
//! directly: every platform access goes through `ssh.*`/
//! `inventory.vps.*`/`inventory.clis.*` primitives on the registry —
//! `ctx.registry.invoke_nested` natively, `cap_call` in the guest.
//! [`core`] holds the shared pure logic both shells run.

#[cfg(not(target_arch = "wasm32"))]
use remotease_registry::{Capability, Registry};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

pub mod core;

#[cfg(not(target_arch = "wasm32"))]
mod install;
#[cfg(not(target_arch = "wasm32"))]
mod list;
#[cfg(not(target_arch = "wasm32"))]
mod remove;

#[cfg(not(target_arch = "wasm32"))]
pub use install::{InstallCapability, UpgradeCapability};
#[cfg(not(target_arch = "wasm32"))]
pub use list::ListCapability;
#[cfg(not(target_arch = "wasm32"))]
pub use remove::RemoveCapability;

/// The app's capabilities as values — `register` installs exactly these,
/// and callers that need the native name set (`plugins install`'s
/// reserved-name check) build it from the same source so the two can
/// never drift.
#[cfg(not(target_arch = "wasm32"))]
pub fn capabilities() -> Vec<Arc<dyn Capability>> {
    vec![
        Arc::new(ListCapability),
        Arc::new(InstallCapability),
        Arc::new(UpgradeCapability),
        Arc::new(RemoveCapability),
    ]
}

/// Register every capability this app provides on `registry` — the
/// in-tree path.
#[cfg(not(target_arch = "wasm32"))]
pub fn register(registry: &Registry) {
    for cap in capabilities() {
        registry.register(cap);
    }
}

//! The `dev` app: turns a managed VPS into a one-click remote dev
//! environment — in-tree capabilities on the registry spine, or a
//! wasm32-wasip1 plugin (`src/bin/dev_plugin.rs`), interface unchanged.
//!
//! Registered capabilities (spec §12 milestone M4):
//! - `dev.setup` — a durable job: probe → `uname -m` → arch → run the
//!   generated install script → verify → `inventory.dev.set`. Not
//!   approval-gated: it installs software the caller asked for and
//!   spends/destroys nothing. The code-server download runs on the VPS.
//! - `dev.status` — install row + `pgrep`/`healthz` probe + live
//!   forward lookup.
//! - `dev.open` — an `ssh.forward` local port-forward; replies with
//!   the `http://127.0.0.1:<port>` URL code-server answers on.
//! - `dev.close` — `ssh.forward_stop` for the box's dev port.
//! - `dev.remote_ssh` — `vps.profile.write` + a `vscode://` deep link
//!   for native VS Code Remote-SSH.
//! - `dev.uninstall` — a durable, approval-gated job parked at the
//!   `uninstall` step before any remote `rm` runs.
//!
//! code-server runs `--bind-addr 127.0.0.1 --auth none`: it is reachable
//! only through the SSH local forward, which itself needs the managed
//! deploy key. No public listener, no second credential.
//!
//! Neither shell touches `Inventory`, `SecretStore`, or the filesystem
//! directly: every platform access goes through `ssh.*`/
//! `inventory.vps.*`/`inventory.dev.*`/`vps.profile.*` primitives on the
//! registry — `ctx.registry.invoke` natively, `cap_call` in the guest.
//! [`core`] holds the shared pure logic both shells run.

#[cfg(not(target_arch = "wasm32"))]
use remotease_registry::{Capability, Registry};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

pub mod core;

#[cfg(not(target_arch = "wasm32"))]
mod open;
#[cfg(not(target_arch = "wasm32"))]
mod setup;
#[cfg(not(target_arch = "wasm32"))]
mod status;
#[cfg(not(target_arch = "wasm32"))]
mod uninstall;

#[cfg(not(target_arch = "wasm32"))]
pub use open::{CloseCapability, OpenCapability, RemoteSshCapability};
#[cfg(not(target_arch = "wasm32"))]
pub use setup::SetupCapability;
#[cfg(not(target_arch = "wasm32"))]
pub use status::StatusCapability;
#[cfg(not(target_arch = "wasm32"))]
pub use uninstall::UninstallCapability;

/// The app's capabilities as values — `register` installs exactly these,
/// and callers that need the native name set (`plugins install`'s
/// reserved-name check) build it from the same source so the two can
/// never drift.
#[cfg(not(target_arch = "wasm32"))]
pub fn capabilities() -> Vec<Arc<dyn Capability>> {
    vec![
        Arc::new(SetupCapability),
        Arc::new(StatusCapability),
        Arc::new(OpenCapability),
        Arc::new(CloseCapability),
        Arc::new(RemoteSshCapability),
        Arc::new(UninstallCapability),
    ]
}

/// Register every capability this app provides on `registry` — the
/// in-tree path. `REMOTEASE_DEV_AS_PLUGIN=1` in `remotease serve` swaps
/// this for loading `dev_plugin.wasm`; the capability names, schemas,
/// flags, and outputs are identical either way.
#[cfg(not(target_arch = "wasm32"))]
pub fn register(registry: &Registry) {
    for cap in capabilities() {
        registry.register(cap);
    }
}

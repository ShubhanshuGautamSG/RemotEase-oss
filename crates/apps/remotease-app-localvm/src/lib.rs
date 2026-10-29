//! The `localvm` app: deploys a lightweight graphical VM on the host
//! Remotease runs on — one click against a predefined, sane spec.
//!
//! Registered capabilities (spec §12 milestone M11):
//! - `localvm.detect` — hypervisor discovery: the `qemu-system-<arch>` /
//!   `qemu-img` binaries on `PATH`, the accel backend the host can use
//!   (`kvm` when `/dev/kvm` is usable, `tcg` otherwise), and the
//!   predefined spec the UI pre-fills so Deploy is one click.
//! - `localvm.deploy` — a durable job: detect → fetch the pinned
//!   sha256-verified image (cached under `<data_dir>/localvm/images/`)
//!   → create the qcow2 data disk → launch a daemonized QEMU → record
//!   the VM. Not approval-gated: it spends local disk/CPU the caller
//!   asked for and destroys nothing.
//! - `localvm.list` / `localvm.status` — records plus live state probed
//!   via the pidfile and the QMP `query-status` command.
//! - `localvm.start` / `localvm.stop` — relaunch a stored spec; graceful
//!   `system_powerdown` (or forced `quit`) over QMP.
//! - `localvm.console` — the loopback VNC endpoint, the `/ws/localvm/
//!   <name>/vnc` browser-console path, and the SSH hostfwd hint.
//! - `localvm.destroy` — a durable, approval-gated (`human_only`) job
//!   that powers off, removes the VM's state dir, and drops its record.
//!
//! Posture: everything is loopback — the VNC display and the SSH
//! hostfwd bind `127.0.0.1` only, QEMU runs `-display none -daemonize`,
//! and control flows through a QMP unix socket inside the VM's
//! `0700` state dir. Downloads are https-only, byte-capped, and
//! sha256-verified; the default image is pinned by digest, never a
//! moving "latest".
//!
//! Native-only: there is deliberately no wasm twin — see Cargo.toml.
//! VM state lives in the `localvm` `app_kv` scope keyed by VM name;
//! the hypervisor is a daemonized child process, never a daemon.

use std::path::PathBuf;
use std::sync::Arc;

use remotease_registry::{Capability, Registry};

pub mod core;
mod cleanup;
mod destroy;
mod detect;
mod discover;
mod host;
mod lifecycle;

pub use cleanup::CleanupCapability;
pub use destroy::DestroyCapability;
pub use detect::DetectCapability;
pub use discover::{AdoptCapability, DiscoverCapability};
pub use lifecycle::{
    ConsoleCapability, ListCapability, StartCapability, StatusCapability, StopCapability,
};

pub mod deploy;
pub use deploy::DeployCapability;

/// The app's capabilities as values, given the data dir VMs live
/// under — `register` installs exactly these, and callers that need the
/// native name set (`plugins install`'s reserved-name check) build it
/// from the same source so the two can never drift.
pub fn capabilities(data_dir: PathBuf) -> Vec<Arc<dyn Capability>> {
    let host = Arc::new(host::Host::new(data_dir));
    vec![
        Arc::new(DetectCapability { host: host.clone() }),
        Arc::new(DeployCapability { host: host.clone() }),
        Arc::new(ListCapability { host: host.clone() }),
        Arc::new(StatusCapability { host: host.clone() }),
        Arc::new(StartCapability { host: host.clone() }),
        Arc::new(StopCapability { host: host.clone() }),
        Arc::new(ConsoleCapability { host: host.clone() }),
        Arc::new(DestroyCapability { host: host.clone() }),
        Arc::new(DiscoverCapability { host: host.clone() }),
        Arc::new(AdoptCapability { host: host.clone() }),
        Arc::new(CleanupCapability { host }),
    ]
}

/// Register every capability this app provides on `registry`.
pub fn register(registry: &Registry, data_dir: PathBuf) {
    for cap in capabilities(data_dir) {
        registry.register(cap);
    }
}

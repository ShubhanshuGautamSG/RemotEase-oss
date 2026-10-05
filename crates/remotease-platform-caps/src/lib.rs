//! Platform primitive capabilities — the low-level ops (`ssh.*`,
//! `secrets.*`, `inventory.vps.*`, `sys.*`) that in-tree apps and Wasm
//! plugins both consume through the registry. They are plain
//! [`remotease_registry::Capability`]s registered at boot, so a plugin's
//! `cap_call` and a native call take the identical path — same auth, same
//! audit, same gates.

mod forward;
mod inventory;
mod managed_file;
mod providers;
mod secrets;
mod ssh;

use std::path::PathBuf;
use std::sync::Arc;

use remotease_providers::AdapterRegistry;
use remotease_registry::{Capability, Registry};

pub use forward::{
    ForwardChild, ForwardInfo, ForwardManager, ForwardSpawner, ForwardSpec, MAX_FORWARDS,
    SshForwardCapability, SshForwardStatusCapability, SshForwardStopCapability,
    SystemForwardSpawner, forward_argv,
};
pub use inventory::{
    DevGetCapability, DevInstall, DevListCapability, DevRemoveCapability, DevSetCapability,
    VpsAddCapability, VpsGetCapability, VpsListCapability, VpsSetCredentialsCapability,
    VpsSetHostKeyCapability, VpsSetStatusCapability, vps_json,
};
pub use managed_file::{KeyfileWriteCapability, ManagedFileWriteCapability};
pub use providers::provider_capabilities;
pub use secrets::{SecretsNewKeyCapability, SecretsPutCapability};
pub use ssh::{SshExecCapability, SshProbeCapability};

/// The platform primitives as values — `register` installs exactly these,
/// and callers that need the native name set (`plugins install`'s
/// reserved-name check) build it from the same source so the two can
/// never drift. The `sys.*` file-write capabilities resolve
/// `dirs::home_dir()` at call time.
pub fn capabilities() -> Vec<Arc<dyn Capability>> {
    capabilities_with_home(None)
}

/// `capabilities` with `home` overriding `dirs::home_dir()` for the
/// `sys.*` file-write capabilities — tests point it at a temp dir.
pub fn capabilities_with_home(home: Option<PathBuf>) -> Vec<Arc<dyn Capability>> {
    capabilities_inner(
        home,
        Arc::new(ForwardManager::new(Arc::new(SystemForwardSpawner))),
    )
}

/// `capabilities` with a `spawner` overriding the real `ssh` child spawn
/// for `ssh.forward` — e2e rigs inject a scripted fake so no real tunnel
/// is required; prod wiring never touches this entry point.
pub fn capabilities_with(
    home: Option<PathBuf>,
    spawner: Arc<dyn ForwardSpawner>,
) -> Vec<Arc<dyn Capability>> {
    capabilities_inner(home, Arc::new(ForwardManager::new(spawner)))
}

fn capabilities_inner(
    home: Option<PathBuf>,
    forwards: Arc<ForwardManager>,
) -> Vec<Arc<dyn Capability>> {
    let caps: Vec<Arc<dyn Capability>> = vec![
        Arc::new(SshExecCapability),
        Arc::new(SshProbeCapability),
        Arc::new(SshForwardCapability::new(forwards.clone())),
        Arc::new(SshForwardStatusCapability::new(forwards.clone())),
        Arc::new(SshForwardStopCapability::new(forwards)),
        Arc::new(SecretsPutCapability),
        Arc::new(SecretsNewKeyCapability),
        Arc::new(VpsGetCapability),
        Arc::new(VpsListCapability),
        Arc::new(VpsAddCapability),
        Arc::new(VpsSetStatusCapability),
        Arc::new(VpsSetCredentialsCapability),
        Arc::new(VpsSetHostKeyCapability),
        Arc::new(DevGetCapability),
        Arc::new(DevSetCapability),
        Arc::new(DevRemoveCapability),
        Arc::new(DevListCapability),
        Arc::new(ManagedFileWriteCapability::new(home.clone())),
        Arc::new(KeyfileWriteCapability::new(home)),
    ];
    caps.into_iter()
        .chain(provider_capabilities(Arc::new(AdapterRegistry::new())))
        .collect()
}

/// Register every platform primitive on `registry`, returning the shared
/// [`ForwardManager`] so the caller can drain it on shutdown.
pub fn register(registry: &Registry) -> Arc<ForwardManager> {
    register_with_home(registry, None)
}

/// Register with `home` overriding `dirs::home_dir()` for the `sys.*`
/// file-write capabilities — tests point it at a temp dir. Returns the
/// shared [`ForwardManager`] for `stop_all` at graceful shutdown.
pub fn register_with_home(registry: &Registry, home: Option<PathBuf>) -> Arc<ForwardManager> {
    register_with_spawner(registry, home, Arc::new(SystemForwardSpawner))
}

/// Register with an explicit [`ForwardSpawner`] — the seam e2e rigs use
/// to script forward children without spawning real `ssh` processes.
pub fn register_with_spawner(
    registry: &Registry,
    home: Option<PathBuf>,
    spawner: Arc<dyn ForwardSpawner>,
) -> Arc<ForwardManager> {
    let forwards = Arc::new(ForwardManager::new(spawner));
    for cap in capabilities_inner(home, forwards.clone()) {
        registry.register(cap);
    }
    forwards
}

//! Platform primitive capabilities — the low-level ops (`ssh.*`,
//! `secrets.*`, `inventory.vps.*`, `sys.*`) that in-tree apps and Wasm
//! plugins both consume through the registry. They are plain
//! [`remotease_registry::Capability`]s registered at boot, so a plugin's
//! `cap_call` and a native call take the identical path — same auth, same
//! audit, same gates.

mod inventory;
mod managed_file;
mod providers;
mod secrets;
mod ssh;

use std::path::PathBuf;
use std::sync::Arc;

use remotease_providers::AdapterRegistry;
use remotease_registry::{Capability, Registry};

pub use inventory::{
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
    let caps: Vec<Arc<dyn Capability>> = vec![
        Arc::new(SshExecCapability),
        Arc::new(SshProbeCapability),
        Arc::new(SecretsPutCapability),
        Arc::new(SecretsNewKeyCapability),
        Arc::new(VpsGetCapability),
        Arc::new(VpsListCapability),
        Arc::new(VpsAddCapability),
        Arc::new(VpsSetStatusCapability),
        Arc::new(VpsSetCredentialsCapability),
        Arc::new(VpsSetHostKeyCapability),
        Arc::new(ManagedFileWriteCapability::new(home.clone())),
        Arc::new(KeyfileWriteCapability::new(home)),
    ];
    caps.into_iter()
        .chain(provider_capabilities(Arc::new(AdapterRegistry::new())))
        .collect()
}

/// Register every platform primitive on `registry`.
pub fn register(registry: &Registry) {
    register_with_home(registry, None);
}

/// Register with `home` overriding `dirs::home_dir()` for the `sys.*`
/// file-write capabilities — tests point it at a temp dir.
pub fn register_with_home(registry: &Registry, home: Option<PathBuf>) {
    for cap in capabilities_with_home(home) {
        registry.register(cap);
    }
}

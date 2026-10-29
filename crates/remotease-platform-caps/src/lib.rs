//! Platform primitive capabilities — the low-level ops (`ssh.*`,
//! `secrets.*`, `inventory.vps.*`, `sys.*`) that in-tree apps and Wasm
//! plugins both consume through the registry. They are plain
//! [`remotease_registry::Capability`]s registered at boot, so a plugin's
//! `cap_call` and a native call take the identical path — same auth, same
//! audit, same gates.

mod activity;
mod backlog;
pub mod cli_bootstrap;
mod forward;
mod inventory;
mod known_hosts;
mod managed_file;
pub mod node_dist;
pub mod plugin_admin;
pub mod plugin_index;
pub mod plugin_registry;
mod providers;
mod secrets;
mod ssh;
pub mod update;

use std::path::PathBuf;
use std::sync::Arc;

use remotease_providers::AdapterRegistry;
use remotease_registry::{Capability, Registry};

pub use activity::{AuditListCapability, AuditNoteCapability};
pub use backlog::{
    BacklogExportCapability, BacklogListCapability, BacklogSuggestCapability,
    BacklogUpdateCapability,
};
pub use cli_bootstrap::{CliBootstrapCapability, CliStatusCapability};
pub use forward::{
    ForwardChild, ForwardInfo, ForwardManager, ForwardSpawner, ForwardSpec, MAX_FORWARDS,
    SshForwardCapability, SshForwardStatusCapability, SshForwardStopCapability,
    SystemForwardSpawner, forward_argv,
};
pub use inventory::{
    ClisGetCapability, ClisListCapability, ClisMergeToolCapability, ClisRecord,
    ClisRemoveCapability, ClisSetCapability, ClisToolState, DevGetCapability, DevInstall,
    DevListCapability, DevRemoveCapability, DevSetCapability, VpsAddCapability,
    VpsDeleteCapability, VpsGetCapability, VpsListCapability, VpsSetCredentialsCapability,
    VpsSetHostKeyCapability, VpsSetStatusCapability, VpsUserCredentialsListCapability,
    VpsUserCredentialsPutCapability, VpsUserCredentialsRemoveCapability, vps_json,
};
pub use known_hosts::{SshKnownHostsCapability, materialize_known_hosts};
pub use managed_file::{KeyfileWriteCapability, ManagedFileWriteCapability};
pub use plugin_admin::{
    PluginAdminBackend, PluginAdminEntry, PluginConsentCapability, PluginListCapability,
    PluginRevokeCapability,
};
pub use plugin_index::{PluginIndex, PluginIndexEntry};
pub use plugin_registry::{
    HttpsIndexFetch, HttpsWasmFetch, IndexFetch, PluginIndexCapability, PluginIndexClient,
    PluginInstallCapability, PluginOutdatedCapability, PluginRegistryBackend,
    PluginUpdateCapability, WasmFetch,
};
pub use providers::{provider_capabilities, provider_capabilities_with_http};
pub use secrets::{SecretsListCapability, SecretsNewKeyCapability, SecretsPutCapability};
pub use ssh::{SshExecCapability, SshProbeCapability};
pub use update::{
    ArtifactFetch, GithubArtifactFetch, GithubUpdateFetch, SelfUpdate, SelfUpdateOutcome,
    UpdateCheckCapability, UpdateFetch,
};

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
        None,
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
    capabilities_inner(home, None, Arc::new(ForwardManager::new(spawner)))
}

fn capabilities_inner(
    home: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    forwards: Arc<ForwardManager>,
) -> Vec<Arc<dyn Capability>> {
    let caps: Vec<Arc<dyn Capability>> = vec![
        Arc::new(SshExecCapability),
        Arc::new(SshProbeCapability),
        Arc::new(SshForwardCapability::new(forwards.clone())),
        Arc::new(SshForwardStatusCapability::new(forwards.clone())),
        Arc::new(SshForwardStopCapability::new(forwards)),
        Arc::new(SshKnownHostsCapability),
        Arc::new(SecretsPutCapability),
        Arc::new(SecretsNewKeyCapability),
        Arc::new(SecretsListCapability),
        Arc::new(VpsGetCapability),
        Arc::new(VpsListCapability),
        Arc::new(VpsAddCapability),
        Arc::new(VpsDeleteCapability),
        Arc::new(VpsSetStatusCapability),
        Arc::new(VpsSetCredentialsCapability),
        Arc::new(VpsSetHostKeyCapability),
        Arc::new(VpsUserCredentialsPutCapability),
        Arc::new(VpsUserCredentialsListCapability),
        Arc::new(VpsUserCredentialsRemoveCapability),
        Arc::new(DevGetCapability),
        Arc::new(DevSetCapability),
        Arc::new(DevRemoveCapability),
        Arc::new(DevListCapability),
        Arc::new(ClisGetCapability),
        Arc::new(ClisSetCapability),
        Arc::new(ClisMergeToolCapability),
        Arc::new(ClisRemoveCapability),
        Arc::new(ClisListCapability),
        Arc::new(ManagedFileWriteCapability::new(home.clone())),
        Arc::new(KeyfileWriteCapability::new(home.clone())),
        Arc::new(CliStatusCapability::managed(home.clone(), data_dir.clone())),
        Arc::new(CliBootstrapCapability::managed(home, data_dir)),
        Arc::new(UpdateCheckCapability::github()),
        Arc::new(BacklogSuggestCapability),
        Arc::new(BacklogListCapability),
        Arc::new(BacklogUpdateCapability),
        Arc::new(BacklogExportCapability),
        Arc::new(AuditNoteCapability),
        Arc::new(AuditListCapability),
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
    register_with_paths(registry, home, None, spawner)
}

/// Register with `data_dir` pinning where the `cli.*` runtime roots itself
/// (`<data-dir>/runtime/`). Server wiring passes `config.data_dir` so the
/// bootstrap prefix and the shell's PATH prelude agree even when
/// `--data-dir` moves the platform state off `~/.remotease`.
pub fn register_with_paths(
    registry: &Registry,
    home: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    spawner: Arc<dyn ForwardSpawner>,
) -> Arc<ForwardManager> {
    let forwards = Arc::new(ForwardManager::new(spawner));
    for cap in capabilities_inner(home, data_dir, forwards.clone()) {
        registry.register(cap);
    }
    forwards
}

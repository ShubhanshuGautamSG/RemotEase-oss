//! Wasm plugin wiring: scan a plugins directory for `*.wasm`, load each
//! module through the wasmtime [`PluginHost`], and register its declared
//! capabilities as [`PluginCapability`] adapters on the registry.
//!
//! [`load_dir`] is the boot path (`serve` and the standalone `remotease
//! mcp` fallback); [`scan_dir`] backs `remotease plugins list` and
//! [`install`] backs `remotease plugins install`. A module that fails to
//! load is logged and skipped — a bad plugin never aborts boot.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_plugins::{PlatformServices, PluginCapability, PluginHandle, PluginHost};
use remotease_registry::{Actor, JobsHandle, Registry};
use remotease_web::PluginInfo;

/// `*.wasm` files under `plugins_dir`, sorted for deterministic load
/// order. Creates the directory when missing; an unwritable or unreadable
/// directory logs and yields an empty list.
async fn wasm_files(plugins_dir: &Path) -> Vec<PathBuf> {
    if let Err(e) = tokio::fs::create_dir_all(plugins_dir).await {
        tracing::error!(dir = %plugins_dir.display(), "cannot create plugins dir: {e}");
        return Vec::new();
    }
    let mut entries = match tokio::fs::read_dir(plugins_dir).await {
        Ok(entries) => entries,
        Err(e) => {
            tracing::error!(dir = %plugins_dir.display(), "cannot read plugins dir: {e}");
            return Vec::new();
        }
    };
    let mut files = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "wasm") {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// A shared plugin host, or `None` (with an error logged) when the
/// wasmtime engine cannot be built — callers degrade to "no plugins"
/// rather than failing.
fn new_host() -> Option<Arc<PluginHost>> {
    match PluginHost::new() {
        Ok(host) => Some(Arc::new(host)),
        Err(e) => {
            tracing::error!("plugin host init failed: {e}");
            None
        }
    }
}

/// The manifest metadata `GET /api/plugins` and `plugins list` report.
fn info_of(handle: &PluginHandle) -> PluginInfo {
    let manifest = &handle.manifest;
    PluginInfo {
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        capabilities: manifest
            .capabilities
            .iter()
            .map(|cap| cap.name.clone())
            .collect(),
    }
}

/// Boot path: load every plugin under `plugins_dir` into one shared host
/// and register each declared capability on `registry`. Returns the
/// metadata list the API and CLI report.
///
/// One [`PluginHost`] serves every plugin so capability-name conflicts
/// between plugins are caught at load. A plugin may not shadow a name
/// already on the registry (a native capability or an earlier plugin):
/// `register` would silently replace it and let the plugin intercept
/// `cap_call` payloads bound for the real capability, so such a module is
/// refused wholesale. Any module that fails to load — malformed bytes,
/// wrong ABI, duplicate id or capability — is logged and skipped; boot
/// continues.
pub async fn load_dir(
    registry: &Registry,
    inventory: &Inventory,
    jobs: &Jobs,
    plugins_dir: &Path,
) -> Vec<PluginInfo> {
    let Some(host) = new_host() else {
        return Vec::new();
    };
    // Plugin job submissions ride the same durable runner — via a detached
    // handle, so services held inside the runner never keep it alive.
    let jobs_handle: Arc<dyn JobsHandle> = Arc::new(jobs.detached());
    let mut infos = Vec::new();
    for path in wasm_files(plugins_dir).await {
        match host.load(&path).await {
            Ok(handle) => {
                let metas = registry.list(&Actor::Human);
                let registered: HashSet<&str> =
                    metas.iter().map(|meta| meta.name.as_str()).collect();
                if let Some(dup) = handle
                    .manifest
                    .capabilities
                    .iter()
                    .find(|cap| registered.contains(cap.name.as_str()))
                {
                    tracing::error!(
                        plugin = %handle.id,
                        capability = %dup.name,
                        path = %path.display(),
                        "plugin declares an already-registered capability; skipped"
                    );
                    continue;
                }
                let services = Arc::new(PlatformServices::new(
                    registry.clone(),
                    inventory.clone(),
                    handle.manifest.clone(),
                    Arc::clone(&host),
                    Arc::clone(&jobs_handle),
                ));
                for cap in PluginCapability::adapters(&handle, &host, &services) {
                    registry.register(cap);
                }
                tracing::info!(plugin = %handle.id, path = %path.display(), "plugin loaded");
                infos.push(info_of(&handle));
            }
            Err(e) => {
                tracing::error!(path = %path.display(), "plugin failed to load: {e}");
            }
        }
    }
    infos
}

/// `remotease plugins list`: load every plugin under `plugins_dir` for its
/// manifest — the same validation boot applies, without registering
/// anything. Load failures are logged and skipped, matching boot.
pub async fn scan_dir(plugins_dir: &Path) -> Vec<PluginInfo> {
    let Some(host) = new_host() else {
        return Vec::new();
    };
    let mut infos = Vec::new();
    for path in wasm_files(plugins_dir).await {
        match host.load(&path).await {
            Ok(handle) => infos.push(info_of(&handle)),
            Err(e) => tracing::error!(path = %path.display(), "plugin failed to load: {e}"),
        }
    }
    infos
}

/// `remotease plugins install <path.wasm>`: validate `source` by loading
/// it alongside the already-installed set, then copy it into
/// `plugins_dir`.
///
/// Validation happens in a host that has first loaded every installed
/// module, so a plugin-id or capability-name conflict fails here instead
/// of surfacing as a skipped load at the next boot. `reserved` holds the
/// names a plugin must never take — the native capabilities boot
/// registers (the caller builds it, honoring swaps like
/// `REMOTEASE_VPS_AS_PLUGIN`). The copy only happens after a successful
/// load, and never overwrites: installing the file that already lives at
/// the destination (or byte-identical contents) is a no-op, while a
/// different file under the same name is refused so one plugin cannot
/// silently replace another.
pub async fn install(
    plugins_dir: &Path,
    source: &Path,
    reserved: &HashSet<String>,
) -> Result<PluginInfo> {
    if source.extension() != Some(std::ffi::OsStr::new("wasm")) {
        anyhow::bail!("{} is not a .wasm file", source.display());
    }
    let file_name = source
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("{} has no file name", source.display()))?;
    let dest = plugins_dir.join(file_name);
    let source_canon = tokio::fs::canonicalize(source)
        .await
        .with_context(|| format!("reading {}", source.display()))?;
    let dest_exists = tokio::fs::try_exists(&dest)
        .await
        .with_context(|| format!("checking {}", dest.display()))?;
    let same_file = dest_exists
        && tokio::fs::canonicalize(&dest)
            .await
            .with_context(|| format!("reading {}", dest.display()))?
            == source_canon;

    // Load the installed set into the validation host first so id and
    // capability conflicts surface now, not at the next boot. A broken
    // installed module is logged and skipped — the same tolerance boot
    // applies — and `source` itself is skipped when it already lives in
    // the dir (installing in place).
    let host = PluginHost::new().context("plugin host init")?;
    for path in wasm_files(plugins_dir).await {
        if tokio::fs::canonicalize(&path).await.ok().as_ref() == Some(&source_canon) {
            continue;
        }
        if let Err(e) = host.load(&path).await {
            tracing::error!(path = %path.display(), "installed plugin failed to load: {e}");
        }
    }
    let handle = host
        .load(source)
        .await
        .with_context(|| format!("{} failed validation", source.display()))?;

    // A plugin may not shadow a native capability either — `register`
    // would silently replace it at boot and let the plugin intercept
    // `cap_call` payloads bound for the real one.
    if let Some(dup) = handle
        .manifest
        .capabilities
        .iter()
        .find(|cap| reserved.contains(&cap.name))
    {
        anyhow::bail!(
            "{} declares capability {} which is a native capability — a plugin may not shadow it",
            source.display(),
            dup.name
        );
    }

    if dest_exists {
        if same_file || tokio::fs::read(&dest).await? == tokio::fs::read(source).await? {
            // Already installed — nothing to copy.
            return Ok(info_of(&handle));
        }
        anyhow::bail!(
            "{} already exists in {} with different contents — remove it before installing",
            file_name.to_string_lossy(),
            plugins_dir.display()
        );
    }

    tokio::fs::create_dir_all(plugins_dir)
        .await
        .with_context(|| format!("creating {}", plugins_dir.display()))?;
    tokio::fs::copy(source, &dest)
        .await
        .with_context(|| format!("copying to {}", dest.display()))?;
    Ok(info_of(&handle))
}

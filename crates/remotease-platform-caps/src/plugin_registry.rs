//! `plugin.index` / `plugin.install` / `plugin.update` /
//! `plugin.outdated` — the distribution surface over the signed plugin
//! catalog (`plugins-index.json`, see [`crate::plugin_index`]).
//!
//! Trust model (M10):
//! - The index is verified against the release key BEFORE any field is
//!   trusted — an unverifiable index is an error, never a partial
//!   fallback. Index trust (release key) is orthogonal to publisher
//!   trust (per-publisher keys): a catalog plugin still lands
//!   `unsigned`/`signature_invalid` when its publisher is untrusted.
//! - `wasm_url` is https only (enforced at index verification); the
//!   download is streamed with a byte cap and sha256-verified before
//!   any byte lands in `plugins/`. Install never activates —
//!   `plugin.consent` stays `human_only` and TOFU
//!   `(plugin_id, wasm_sha256)` binding + revoked tombstones govern
//!   execution exactly as in M8/M9.
//! - `plugin.install`/`plugin.update` are `long_running` job-scoped
//!   capabilities — NOT `human_only`, NOT `destructive`: agents may
//!   stage bytes; only a human consents them into execution.
//! - Drift (installed sha ≠ index sha for the SAME version) is
//!   reported by `plugin.outdated` but `plugin.update` refuses to
//!   overwrite it — local tampering or a re-signed release needs a
//!   human, not a silent reinstall.
//!
//! The fetches are seams ([`IndexFetch`] for the catalog, [`WasmFetch`]
//! for artifacts): prod streams HTTPS, tests inject fixtures — no live
//! network in the trust path.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ed25519_dalek::VerifyingKey;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};

use crate::plugin_admin::PluginAdminEntry;
use crate::plugin_index::{PluginIndex, PluginIndexEntry, is_https_url, verify_index};
use crate::update::release_pubkey;

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn invalid(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::InvalidInput(msg.into())
}

fn unavailable(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Unavailable(msg.into())
}

/// Where prod fetches the catalog when `remotease.plugin_index_url` is
/// unset: `plugins-index.json` attached to the repo's latest release.
pub const DEFAULT_INDEX_URL: &str =
    "https://github.com/shubhanshugautam90/Remotease/releases/latest/download/plugins-index.json";

/// Total budget for the index fetch — a stalled response errors the
/// call, it never parks.
const INDEX_TIMEOUT: Duration = Duration::from_secs(30);

/// The catalog is a pointer to URLs, not a payload store — anything
/// past 1 MiB is malformed, not big.
const INDEX_MAX_BYTES: usize = 1024 * 1024;

/// How long a verified index is reused before the next call refetches —
/// keeps `plugin.outdated`/browse cheap without going stale.
const INDEX_CACHE_TTL: Duration = Duration::from_secs(300);

/// Total budget for a wasm download — the artifact is capped small but
/// a slow mirror still gets a bounded window.
const WASM_TIMEOUT: Duration = Duration::from_secs(300);

/// Sandboxed guest modules are small — 8 MiB is generous headroom.
const WASM_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// `url` with credentials stripped — a self-hosted catalog URL may
/// carry userinfo, and neither logs nor the `source` field may echo it.
fn sanitized_url(url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        return parsed.to_string();
    }
    // Unparseable: an '@' anywhere could carry `user[:pass]@` material
    // a parser can't isolate — redact the whole URL rather than risk
    // echoing credentials; an '@'-free URL has nothing to leak.
    if url.contains('@') {
        "[redacted-url]".to_string()
    } else {
        url.to_string()
    }
}

/// A fetch failure that can never carry credentials: reqwest's `Error`
/// Display embeds the full request URL — `user:pass@` included — which
/// would leak a credentialed `plugin_index_url`/`wasm_url` into API
/// bodies, job error records, and logs. `without_url` strips it; the
/// sanitized URL goes back on for context.
fn fetch_failed(what: &str, e: reqwest::Error, url: &str) -> CapabilityError {
    unavailable(format!(
        "{what} fetch failed: {} ({})",
        e.without_url(),
        sanitized_url(url)
    ))
}

// ------------------------------------------------------------------
// Fetch seams — prod HTTPS, tests fixture-driven.
// ------------------------------------------------------------------

/// The catalog-fetch seam. `PluginIndexClient` takes one so tests
/// inject fixture bodies — no live network in the trust path.
#[async_trait]
pub trait IndexFetch: Send + Sync {
    /// GET `url` and return the bounded body, or a typed error —
    /// `Unavailable` for transport/HTTP failures, `InvalidInput` when
    /// the response exceeds [`INDEX_MAX_BYTES`].
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, CapabilityError>;
}

/// Prod fetch: GET `url` over HTTPS, ~30s total budget, 1 MiB cap.
pub struct HttpsIndexFetch;

#[async_trait]
impl IndexFetch for HttpsIndexFetch {
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, CapabilityError> {
        let client = reqwest::Client::builder()
            .timeout(INDEX_TIMEOUT)
            // Same no-redirect rule as the wasm fetch — the configured
            // catalog URL is the only trusted origin for the index.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| internal(format!("plugin index client: {e}")))?;
        let mut resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| fetch_failed("plugin index", e, url))?
            .error_for_status()
            .map_err(|e| fetch_failed("plugin index", e, url))?;
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| fetch_failed("plugin index", e, url))?
        {
            if body.len() + chunk.len() > INDEX_MAX_BYTES {
                return Err(invalid("plugin index exceeds the 1 MiB cap"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

/// The artifact-download seam — prod streams `wasm_url` into `dest`,
/// tests inject fixture bytes. `dest` is a temp path inside the plugins
/// dir so the final rename never crosses filesystems; on error `dest`
/// may hold a partial download and the caller must not use it.
#[async_trait]
pub trait WasmFetch: Send + Sync {
    async fn fetch(&self, url: &str, dest: &Path) -> Result<(), CapabilityError>;
}

/// Prod fetch: GET `url` streamed to disk under the 8 MiB cap — the
/// wasm is never buffered whole in memory.
pub struct HttpsWasmFetch;

#[async_trait]
impl WasmFetch for HttpsWasmFetch {
    async fn fetch(&self, url: &str, dest: &Path) -> Result<(), CapabilityError> {
        use tokio::io::AsyncWriteExt as _;
        let client = reqwest::Client::builder()
            .timeout(WASM_TIMEOUT)
            // No redirects: the signed index chose this exact URL, so a
            // 3xx is a refusal, not a hop — it also closes the
            // catalog-URL → internal-host redirect vector.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| internal(format!("plugin wasm client: {e}")))?;
        let mut resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| fetch_failed("plugin wasm download", e, url))?
            .error_for_status()
            .map_err(|e| fetch_failed("plugin wasm download", e, url))?;
        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|e| internal(format!("write plugin wasm: {e}")))?;
        let mut written = 0u64;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| fetch_failed("plugin wasm download", e, url))?
        {
            written += chunk.len() as u64;
            if written > WASM_MAX_BYTES {
                return Err(invalid("plugin wasm exceeds the 8 MiB cap"));
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| internal(format!("write plugin wasm: {e}")))?;
        }
        file.flush()
            .await
            .map_err(|e| internal(format!("write plugin wasm: {e}")))?;
        Ok(())
    }
}

// ------------------------------------------------------------------
// The verified-index client — fetch, verify, short-term cache.
// ------------------------------------------------------------------

/// Fetches `plugins-index.json` through an [`IndexFetch`], verifies it
/// against the release key, and caches the VERIFIED index for
/// [`INDEX_CACHE_TTL`]. Every capability that needs the catalog shares
/// one client so a browse plus an install costs one fetch — and every
/// real fetch is logged (sanitized URL only).
pub struct PluginIndexClient {
    url: String,
    fetch: Arc<dyn IndexFetch>,
    pubkey: VerifyingKey,
    /// `Some((fetched_at, index))` — only verified indexes ever land
    /// here; a failed verify leaves the previous cache (or none).
    cache: tokio::sync::Mutex<Option<(Instant, PluginIndex)>>,
}

impl PluginIndexClient {
    /// Production wiring: HTTPS fetch verified under the committed
    /// release pubkey — the same trust root as `update.json`. The index
    /// URL is itself a trust root (it chooses which wasm_url/sha/sig an
    /// install lands), so a non-https scheme refuses at construction.
    pub fn new(url: impl Into<String>) -> Result<Self, CapabilityError> {
        Self::with_fetch(url, Arc::new(HttpsIndexFetch), release_pubkey())
    }

    /// Custom fetch + trust root — the test seam (fixture indexes
    /// signed by fixture keys) and non-default catalog sources. The
    /// https gate holds here too: loopback test fixtures still name
    /// `https://…` URLs because the fetch seam never dials.
    pub fn with_fetch(
        url: impl Into<String>,
        fetch: Arc<dyn IndexFetch>,
        pubkey: VerifyingKey,
    ) -> Result<Self, CapabilityError> {
        let url = url.into();
        if !is_https_url(&url) {
            return Err(invalid(format!(
                "plugin_index_url must be https — the catalog URL is a trust root: {}",
                sanitized_url(&url)
            )));
        }
        Ok(Self {
            url,
            fetch,
            pubkey,
            cache: tokio::sync::Mutex::new(None),
        })
    }

    /// The configured catalog URL — report it via
    /// [`sanitized_url`], never verbatim in logs.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The verified index: cached for [`INDEX_CACHE_TTL`], otherwise
    /// fetched and verified now. Fails closed — an unreachable or
    /// unverifiable catalog is an error, never a partial result.
    ///
    /// The cache mutex is held across the fetch: concurrent callers
    /// collapse into a single in-flight request (single-flight), so a
    /// slower stale fetch can never overwrite a fresher verified index.
    pub async fn index(&self) -> Result<PluginIndex, CapabilityError> {
        let mut cache = self.cache.lock().await;
        if let Some((fetched_at, index)) = &*cache
            && fetched_at.elapsed() < INDEX_CACHE_TTL
        {
            return Ok(index.clone());
        }
        let bytes = self.fetch.fetch(&self.url).await?;
        // The fetch seam is trusted with streaming, not the cap —
        // enforce the bound here so an injected fetcher can't feed an
        // unbounded body to the parser.
        if bytes.len() > INDEX_MAX_BYTES {
            return Err(invalid(format!(
                "plugin index exceeds the {} MiB cap",
                INDEX_MAX_BYTES / (1024 * 1024)
            )));
        }
        // Signature gate: nothing in the index is trusted until this
        // returns Ok — a forged catalog errors here and never caches.
        let index = verify_index(&bytes, &self.pubkey)?;
        tracing::info!(
            source = %sanitized_url(&self.url),
            bytes = bytes.len(),
            "plugin index fetched and verified"
        );
        *cache = Some((Instant::now(), index.clone()));
        Ok(index)
    }
}

// ------------------------------------------------------------------
// Backend — the installed-plugin operations the surface drives.
// Implemented by `remotease-core`'s plugin manager.
// ------------------------------------------------------------------

/// The plugin-manager surface [`plugin.install`]/[`plugin.update`]/[`plugin.outdated`]
/// drive: the installed list (which doubles as the post-install rescan —
/// the [`crate::plugin_admin::PluginAdminBackend::plugins`] contract
/// already allows rescanning) and the directory staged bytes land in.
/// Bound to the same admin object as [`crate::plugin_admin::PluginAdminBackend`].
#[async_trait]
pub trait PluginRegistryBackend: Send + Sync {
    /// Every plugin discovered under the plugins dir — the same list
    /// `plugin.list` reports. Called after bytes land so the job result
    /// carries the post-scan state (consent, signature verdict).
    async fn plugins(&self) -> Vec<PluginAdminEntry>;

    /// Where `<id>.wasm` and `<id>.wasm.sig` install.
    fn plugins_dir(&self) -> PathBuf;

    /// The plugin id the staged wasm's own manifest declares — `Err`
    /// when the module cannot be evaluated at all. Install/update call
    /// this BEFORE bytes land: a catalog entry may only plant a wasm
    /// that declares its own id. Without it, an entry `evil` shipping a
    /// wasm that declares `victim` would install as `evil.wasm` but
    /// shadow `victim` on rescan — the loader keys on the manifest id,
    /// and the duplicate's signature verdict (unsigned, or an
    /// unverifiable publisher) wins, flipping the real plugin to
    /// `signature_invalid`.
    async fn manifest_id(&self, wasm_path: &Path) -> Result<String, CapabilityError>;
}

// ------------------------------------------------------------------
// Shared helpers
// ------------------------------------------------------------------

/// The catalog's entry for `plugin_id` — its highest semver, so update
/// targets the latest release when the index lists several.
fn resolve_entry<'i>(index: &'i PluginIndex, plugin_id: &str) -> Option<&'i PluginIndexEntry> {
    index
        .entries
        .iter()
        .filter(|e| e.id == plugin_id)
        .filter_map(|e| semver::Version::parse(&e.version).ok().map(|v| (v, e)))
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, e)| e)
}

/// Serializes the commit half of staging jobs. Downloads can overlap,
/// but the installed-state recheck + file swap must be atomic vs.
/// sibling jobs: two `plugin.update`s on successive releases could
/// otherwise both pass their pre-download checks and land out of
/// version order (the slower older job overwriting the newer).
static STAGE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The update guard re-evaluated against a FRESH installed list —
/// called at submit, pre-download, and under [`STAGE_LOCK`] right
/// before the commit, so a sibling job that landed first is caught.
async fn check_still_updatable(
    admin: &Arc<dyn PluginRegistryBackend>,
    index: &PluginIndex,
    entry: &PluginIndexEntry,
    dest: &Path,
) -> Result<(), CapabilityError> {
    let installed = admin.plugins().await;
    match installed.iter().find(|p| p.id == entry.id) {
        Some(current) => {
            if is_drifted(index, current) {
                return Err(invalid(format!(
                    "plugin {} has drifted from the catalog — a human must re-install deliberately",
                    entry.id
                )));
            }
            check_update_target(current, entry)
        }
        None => {
            // Broken install (the repair path) or removed meanwhile:
            // update only proceeds while a `.wasm` is there to replace.
            if !tokio::fs::try_exists(dest)
                .await
                .map_err(|e| internal(format!("check {}: {e}", dest.display())))?
            {
                Err(CapabilityError::NotFound(format!(
                    "plugin {} is no longer installed",
                    entry.id
                )))
            } else {
                Ok(())
            }
        }
    }
}

/// The install guard re-evaluated under [`STAGE_LOCK`]: refuse if a
/// sibling already installed this id or the `.wasm` exists on disk.
async fn check_still_installable(
    admin: &Arc<dyn PluginRegistryBackend>,
    entry: &PluginIndexEntry,
    dest: &Path,
) -> Result<(), CapabilityError> {
    let installed = admin.plugins().await;
    let occupied = installed.iter().any(|p| p.id == entry.id)
        || tokio::fs::try_exists(dest)
            .await
            .map_err(|e| internal(format!("check {}: {e}", dest.display())))?;
    if occupied {
        return Err(invalid(format!(
            "{} already installed — plugin.install never clobbers; use plugin.update",
            entry.id
        )));
    }
    Ok(())
}

/// Commit `part` + the catalog's `sig` onto `dest`/`dest_sig` as one
/// operation. The existing wasm and sidecar first move to `.prev`
/// backups; any mid-commit error rolls them back so a failed job never
/// strands NEW bytes under an OLD signature (the rescan would reject
/// the mismatched pair and deactivate a working plugin). Leftover
/// `.prev`/`.sig.part` names are inert — the plugin scan only reads
/// `*.wasm`/`*.wasm.sig`.
fn commit_staged(
    part: &Path,
    dest: &Path,
    sig: &str,
    dest_sig: &Path,
) -> Result<(), CapabilityError> {
    let prev = dest.with_extension("wasm.prev");
    let prev_sig = dest_sig.with_extension("sig.prev");
    let sig_part = dest_sig.with_extension("sig.part");
    #[cfg(unix)]
    fn private(path: &Path) -> Result<(), CapabilityError> {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| internal(format!("chmod {}: {e}", path.display())))
    }
    #[cfg(not(unix))]
    fn private(_path: &Path) -> Result<(), CapabilityError> {
        Ok(())
    }

    let mut moved_new = false;
    let mut old_wasm = false;
    let mut old_sig = false;
    let result = (|| -> Result<(), CapabilityError> {
        // Stage the sidecar content first — a failure here leaves the
        // live pair untouched because nothing has moved yet.
        if !sig.is_empty() {
            std::fs::write(&sig_part, sig)
                .map_err(|e| internal(format!("write {}: {e}", sig_part.display())))?;
            private(&sig_part)?;
        }
        if dest.exists() {
            std::fs::rename(dest, &prev)
                .map_err(|e| internal(format!("backup {}: {e}", dest.display())))?;
            old_wasm = true;
        }
        if dest_sig.exists() {
            std::fs::rename(dest_sig, &prev_sig)
                .map_err(|e| internal(format!("backup {}: {e}", dest_sig.display())))?;
            old_sig = true;
        }
        std::fs::rename(part, dest)
            .map_err(|e| internal(format!("install {}: {e}", dest.display())))?;
        moved_new = true;
        private(dest)?;
        if !sig.is_empty() {
            std::fs::rename(&sig_part, dest_sig)
                .map_err(|e| internal(format!("install {}: {e}", dest_sig.display())))?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        // Best-effort rollback: drop half-landed new bytes, restore the
        // pair this commit backed up. (Only our own backups — a stale
        // `.prev` from an earlier crash is never restored over a live
        // file.)
        if moved_new {
            let _ = std::fs::remove_file(dest);
        }
        if old_wasm {
            let _ = std::fs::rename(&prev, dest);
        }
        if old_sig {
            let _ = std::fs::rename(&prev_sig, dest_sig);
        }
        let _ = std::fs::remove_file(&sig_part);
        return Err(e);
    }
    let _ = std::fs::remove_file(&prev);
    let _ = std::fs::remove_file(&prev_sig);
    let _ = std::fs::remove_file(&sig_part);
    Ok(())
}

/// Installed sha ≠ index sha for the SAME version — a drifted plugin
/// (local tampering or a re-signed release). `plugin.outdated` reports
/// it; `plugin.update` refuses to overwrite it.
fn is_drifted(index: &PluginIndex, installed: &PluginAdminEntry) -> bool {
    let Ok(installed_v) = semver::Version::parse(&installed.version) else {
        return false;
    };
    index
        .entries
        .iter()
        .filter(|e| e.id == installed.id)
        .any(|e| {
            semver::Version::parse(&e.version).ok().as_ref() == Some(&installed_v)
                && !e.wasm_sha256.eq_ignore_ascii_case(&installed.wasm_sha256)
        })
}

/// The update-ordering guard: the resolved catalog entry must be a
/// strictly newer semver than the installed version. Refuses a no-op
/// reinstall of the same version, a silent downgrade, and — failing
/// closed like `is_drifted`'s parse guard — an installed version that
/// isn't semver at all (a human re-installs deliberately rather than
/// update guessing at ordering).
fn check_update_target(
    installed: &PluginAdminEntry,
    entry: &PluginIndexEntry,
) -> Result<(), CapabilityError> {
    let latest = semver::Version::parse(&entry.version)
        .map_err(|_| internal(format!("index entry {} version is not semver", entry.id)))?;
    let Ok(installed_v) = semver::Version::parse(&installed.version) else {
        return Err(invalid(format!(
            "plugin {} has unparseable installed version {:?} — remove it and re-install deliberately",
            installed.id, installed.version
        )));
    };
    if latest == installed_v {
        return Err(invalid(format!(
            "plugin {} is already at {} — nothing to update",
            installed.id, installed.version
        )));
    }
    if latest < installed_v {
        return Err(invalid(format!(
            "plugin {} is at {}, newer than the catalog's {} — refusing to downgrade",
            installed.id, installed.version, entry.version
        )));
    }
    Ok(())
}

/// Hex sha256 of a file — the downloaded wasm is compared against the
/// verified index entry before it lands in `plugins/`.
fn sha256_file(path: &Path) -> Result<String, CapabilityError> {
    use sha2::{Digest, Sha256};
    let mut file =
        std::fs::File::open(path).map_err(|e| internal(format!("read plugin wasm: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)
            .map_err(|e| internal(format!("hash plugin wasm: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn plugin_id_input(input: &Value) -> Result<&str, CapabilityError> {
    input["plugin_id"]
        .as_str()
        .ok_or_else(|| invalid("plugin_id must be a string"))
}

// ------------------------------------------------------------------
// plugin.index — browse the verified catalog.
// ------------------------------------------------------------------

/// `plugin.index{}` → `{entries, generated_at, source}` — the verified
/// catalog's entries. A plain read: not `human_only`, not
/// `long_running`.
pub struct PluginIndexCapability {
    index: Arc<PluginIndexClient>,
}

impl PluginIndexCapability {
    pub fn new(index: Arc<PluginIndexClient>) -> Self {
        Self { index }
    }
}

#[async_trait]
impl Capability for PluginIndexCapability {
    fn name(&self) -> &'static str {
        "plugin.index"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({ "type": "object", "additionalProperties": false }),
            output: json!({
                "type": "object",
                "properties": {
                    "entries": { "type": "array" },
                    "generated_at": { "type": "integer" },
                    "source": { "type": "string" }
                },
                "required": ["entries", "generated_at", "source"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let index = self.index.index().await?;
        // Entries leave as verified EXCEPT `wasm_url`: a credentialed
        // catalog URL is trusted input for the server-side fetcher but
        // must never be forwarded to callers — MCP agents included.
        let entries: Vec<PluginIndexEntry> = index
            .entries
            .iter()
            .cloned()
            .map(|mut e| {
                e.wasm_url = sanitized_url(&e.wasm_url);
                e
            })
            .collect();
        Ok(json!({
            "entries": entries,
            "generated_at": index.generated_at,
            // The configured source — sanitized so a credentialed URL
            // can never reach the API surface.
            "source": sanitized_url(self.index.url()),
        }))
    }
}

// ------------------------------------------------------------------
// plugin.outdated — installed vs catalog.
// ------------------------------------------------------------------

/// `plugin.outdated{}` → `{updates: [{plugin_id, installed_version,
/// latest_version, kind}]}` — `outdated` when a newer semver exists in
/// the catalog, `drifted` when the installed sha differs from the
/// index sha for the same version.
pub struct PluginOutdatedCapability {
    index: Arc<PluginIndexClient>,
    admin: Arc<dyn PluginRegistryBackend>,
}

impl PluginOutdatedCapability {
    pub fn new(index: Arc<PluginIndexClient>, admin: Arc<dyn PluginRegistryBackend>) -> Self {
        Self { index, admin }
    }
}

#[async_trait]
impl Capability for PluginOutdatedCapability {
    fn name(&self) -> &'static str {
        "plugin.outdated"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({ "type": "object", "additionalProperties": false }),
            output: json!({
                "type": "object",
                "properties": { "updates": { "type": "array" } },
                "required": ["updates"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let index = self.index.index().await?;
        let mut updates = Vec::new();
        for installed in self.admin.plugins().await {
            let Ok(installed_v) = semver::Version::parse(&installed.version) else {
                continue;
            };
            if is_drifted(&index, &installed) {
                updates.push(json!({
                    "plugin_id": installed.id,
                    "installed_version": installed.version,
                    "latest_version": resolve_entry(&index, &installed.id)
                        .map(|e| e.version.clone())
                        .unwrap_or_else(|| installed.version.clone()),
                    "kind": "drifted",
                }));
                continue;
            }
            if let Some(entry) = resolve_entry(&index, &installed.id)
                && semver::Version::parse(&entry.version)
                    .map(|v| v > installed_v)
                    .unwrap_or(false)
            {
                updates.push(json!({
                    "plugin_id": installed.id,
                    "installed_version": installed.version,
                    "latest_version": entry.version,
                    "kind": "outdated",
                }));
            }
        }
        Ok(json!({ "updates": updates }))
    }
}

// ------------------------------------------------------------------
// plugin.install / plugin.update — job-scoped staging.
// ------------------------------------------------------------------

/// `plugin.install{plugin_id}` → `{job_id}` — submits the staging job:
/// download `wasm_url` (streamed, 8 MiB cap) → sha256 check → write
/// `<id>.wasm` + `<id>.wasm.sig` → rescan → report the landed state.
/// `long_running`, neither `human_only` nor `destructive`: agents may
/// stage bytes; only a human consents them into execution.
pub struct PluginInstallCapability {
    index: Arc<PluginIndexClient>,
    wasm: Arc<dyn WasmFetch>,
    admin: Arc<dyn PluginRegistryBackend>,
}

impl PluginInstallCapability {
    pub fn new(
        index: Arc<PluginIndexClient>,
        wasm: Arc<dyn WasmFetch>,
        admin: Arc<dyn PluginRegistryBackend>,
    ) -> Self {
        Self { index, wasm, admin }
    }
}

#[async_trait]
impl Capability for PluginInstallCapability {
    fn name(&self) -> &'static str {
        "plugin.install"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "plugin_id": { "type": "string" } },
                "required": ["plugin_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            long_running: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let plugin_id = plugin_id_input(&input)?;
        let index = self.index.index().await?;
        let entry = resolve_entry(&index, plugin_id).ok_or_else(|| {
            CapabilityError::NotFound(format!("plugin {plugin_id} is not in the index"))
        })?;
        // Install never clobbers — the same-id path is plugin.update.
        if self.admin.plugins().await.iter().any(|p| p.id == plugin_id) {
            return Err(invalid(format!(
                "plugin {plugin_id} is already installed — use plugin.update"
            )));
        }
        let job_id = ctx
            .jobs
            .submit(
                Arc::new(PluginStageJob {
                    entry: entry.clone(),
                    index,
                    wasm: Arc::clone(&self.wasm),
                    admin: Arc::clone(&self.admin),
                    update: false,
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    requires_approval: false,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// `plugin.update{plugin_id}` → `{job_id}` — the install job for an id
/// already installed. Refuses `drifted` plugins: an installed sha that
/// differs from the index sha for the same version means local
/// tampering or a re-signed release — a human must re-install
/// deliberately, not silently overwrite. Refuses anything that isn't a
/// real upgrade (catalog latest ≤ installed, or an installed version
/// that isn't semver): no silent downgrades, no no-op reinstalls.
/// Doubles as the broken-install repair path: a `<id>.wasm` on disk
/// that fails manifest eval is invisible to `plugins()`, so install
/// refuses to clobber it — update re-stages it from the catalog.
pub struct PluginUpdateCapability {
    index: Arc<PluginIndexClient>,
    wasm: Arc<dyn WasmFetch>,
    admin: Arc<dyn PluginRegistryBackend>,
}

impl PluginUpdateCapability {
    pub fn new(
        index: Arc<PluginIndexClient>,
        wasm: Arc<dyn WasmFetch>,
        admin: Arc<dyn PluginRegistryBackend>,
    ) -> Self {
        Self { index, wasm, admin }
    }
}

#[async_trait]
impl Capability for PluginUpdateCapability {
    fn name(&self) -> &'static str {
        "plugin.update"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "plugin_id": { "type": "string" } },
                "required": ["plugin_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            long_running: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let plugin_id = plugin_id_input(&input)?;
        let index = self.index.index().await?;
        let entry = resolve_entry(&index, plugin_id).ok_or_else(|| {
            CapabilityError::NotFound(format!("plugin {plugin_id} is not in the index"))
        })?;
        let installed = self.admin.plugins().await;
        match installed.iter().find(|p| p.id == plugin_id) {
            Some(current) => {
                if is_drifted(&index, current) {
                    return Err(invalid(format!(
                        "plugin {plugin_id} has drifted from the catalog (installed sha ≠ index sha for {}) — remove it and re-install deliberately",
                        current.version
                    )));
                }
                check_update_target(current, entry)?;
            }
            None => {
                // Broken install: a `<id>.wasm` on disk that failed
                // manifest eval is invisible to plugins() — update is
                // the repair path that re-stages it from the catalog.
                // Its version/sha can't be trusted, so no ordering or
                // drift check applies.
                let broken = self.admin.plugins_dir().join(format!("{}.wasm", entry.id));
                if !tokio::fs::try_exists(&broken)
                    .await
                    .map_err(|e| internal(format!("check {}: {e}", broken.display())))?
                {
                    return Err(CapabilityError::NotFound(format!(
                        "plugin {plugin_id} is not installed — use plugin.install"
                    )));
                }
            }
        }
        let job_id = ctx
            .jobs
            .submit(
                Arc::new(PluginStageJob {
                    entry: entry.clone(),
                    index,
                    wasm: Arc::clone(&self.wasm),
                    admin: Arc::clone(&self.admin),
                    update: true,
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    requires_approval: false,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The durable job `plugin.install`/`plugin.update` submit. Downloads
/// the catalog entry's wasm into a temp file inside the plugins dir,
/// verifies its sha256 against the VERIFIED index entry, then renames
/// it into place (0600) with its `.sig` sidecar — a sha mismatch or
/// failed download never lands a byte in `plugins/`. Nothing executes:
/// the post-write rescan reports the plugin's gate state and consent
/// decides execution, exactly as a manual `plugins install`.
struct PluginStageJob {
    entry: PluginIndexEntry,
    /// The verified index — the in-job drift re-check compares against
    /// the same-version entry, not just `entry` (the latest).
    index: PluginIndex,
    wasm: Arc<dyn WasmFetch>,
    admin: Arc<dyn PluginRegistryBackend>,
    /// `plugin.update` semantics: same-id overwrite allowed, drifted
    /// refused; `plugin.install` refuses to clobber outright.
    update: bool,
}

#[async_trait]
impl JobHandler for PluginStageJob {
    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let action = if self.update { "update" } else { "install" };
        // Logs carry plugin_id + version + truncated sha — never the
        // wasm_url, which could embed credentials on self-hosted
        // catalogs.
        let short_sha: String = self.entry.wasm_sha256.chars().take(12).collect();
        job.log(&format!(
            "plugin.{action} {} {} (sha256:{short_sha}…)",
            self.entry.id, self.entry.version
        ))
        .await?;

        let dir = self.admin.plugins_dir();
        let dest = dir.join(format!("{}.wasm", self.entry.id));
        let dest_sig = dir.join(format!("{}.wasm.sig", self.entry.id));

        if self.update {
            // Re-verify inside the job — the installed set can change
            // between submit and run. A drifted plugin or a
            // now-not-an-upgrade is still refused here even if the
            // problem appeared after submission.
            check_still_updatable(&self.admin, &self.index, &self.entry, &dest).await?;
        } else {
            check_still_installable(&self.admin, &self.entry, &dest).await?;
        }

        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| internal(format!("create plugins dir: {e}")))?;

        // Unique .part in the same dir: the final rename never crosses
        // filesystems, and the guard removes it on every failure path.
        job.checkpoint("download").await?;
        let part_guard = tempfile::Builder::new()
            .prefix(&format!(".{}-", self.entry.id))
            .suffix(".wasm.part")
            .tempfile_in(&dir)
            .map_err(|e| internal(format!("create download temp file: {e}")))?;
        self.wasm
            .fetch(&self.entry.wasm_url, part_guard.path())
            .await?;

        // The sha256 gate: no unverified byte lands in plugins/.
        // Hashing up to 8 MiB is blocking work — the same
        // spawn_blocking treatment as the rename/install step.
        job.checkpoint("verify").await?;
        let part_path = part_guard.path().to_path_buf();
        let digest = tokio::task::spawn_blocking(move || sha256_file(&part_path))
            .await
            .map_err(|e| internal(format!("sha256 task panicked: {e}")))??;
        if !digest.eq_ignore_ascii_case(&self.entry.wasm_sha256) {
            return Err(invalid(format!(
                "plugin {} wasm sha256 mismatch — nothing installed",
                self.entry.id
            )));
        }

        // The manifest-id gate: the wasm must declare the same id the
        // catalog lists it under — the loader keys on the manifest id,
        // so a wasm declaring another id would silently shadow (or be
        // shadowed by) a different plugin on rescan.
        job.checkpoint("inspect").await?;
        let declared = self.admin.manifest_id(part_guard.path()).await?;
        if declared != self.entry.id {
            return Err(invalid(format!(
                "plugin {} wasm declares plugin id {declared} — refusing to install",
                self.entry.id
            )));
        }

        job.checkpoint("install").await?;
        // Serialize commits across jobs: the recheck below and the file
        // swap are one critical section, so a slower sibling job can't
        // overwrite a newer version that committed while it downloaded.
        let _stage_guard = STAGE_LOCK.lock().await;
        if self.update {
            check_still_updatable(&self.admin, &self.index, &self.entry, &dest).await?;
        } else {
            check_still_installable(&self.admin, &self.entry, &dest).await?;
        }

        let dest_for_move = dest.clone();
        let sig_for_move = dest_sig.clone();
        let sig = self.entry.sig.trim().to_string();
        let part = part_guard.path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            commit_staged(&part, &dest_for_move, &sig, &sig_for_move)
        })
        .await
        .map_err(|e| internal(format!("install task panicked: {e}")))??;
        // The rename moved the temp path — disarm the guard's cleanup.
        let _ = part_guard.keep();

        // Rescan: the reported state is the consent/signature verdict
        // the next `plugin.list` would give — install never activates.
        job.checkpoint("rescan").await?;
        let scanned = self
            .admin
            .plugins()
            .await
            .into_iter()
            .find(|p| p.id == self.entry.id);
        let (signature, publisher) = match &scanned {
            Some(p) if p.signature_invalid => ("signature_invalid", p.verified_publisher.clone()),
            Some(p) if p.verified_publisher.is_some() => ("verified", p.verified_publisher.clone()),
            _ => ("unsigned", None),
        };
        Ok(json!({
            "plugin_id": self.entry.id,
            "version": self.entry.version,
            "wasm_sha256": digest,
            "signature": signature,
            "publisher": publisher,
            "consented": scanned.as_ref().is_some_and(|p| p.consented),
            "awaiting_consent": scanned.as_ref().is_some_and(|p| p.awaiting_consent),
            "listed": scanned.is_some(),
        }))
    }
}

/// The `plugin.*` distribution surface bound to `admin` + `index` —
/// register alongside `plugin_admin::capabilities` before plugins load
/// so no plugin may shadow it. Prod wasm downloads stream HTTPS.
pub fn capabilities(
    admin: Arc<dyn PluginRegistryBackend>,
    index: Arc<PluginIndexClient>,
) -> Vec<Arc<dyn Capability>> {
    capabilities_with(admin, index, Arc::new(HttpsWasmFetch))
}

/// [`capabilities`] with an injected [`WasmFetch`] — the seam tests
/// and non-default deploys use.
pub fn capabilities_with(
    admin: Arc<dyn PluginRegistryBackend>,
    index: Arc<PluginIndexClient>,
    wasm: Arc<dyn WasmFetch>,
) -> Vec<Arc<dyn Capability>> {
    vec![
        Arc::new(PluginIndexCapability::new(Arc::clone(&index))),
        Arc::new(PluginOutdatedCapability::new(
            Arc::clone(&index),
            Arc::clone(&admin),
        )),
        Arc::new(PluginInstallCapability::new(
            Arc::clone(&index),
            Arc::clone(&wasm),
            Arc::clone(&admin),
        )),
        Arc::new(PluginUpdateCapability::new(index, wasm, admin)),
    ]
}

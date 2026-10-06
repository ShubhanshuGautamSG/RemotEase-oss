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
//!   configured `plugin_index_url` is https only too — the catalog URL
//!   is a trust root (the verified index decides which
//!   wasm_url+sha256+sig an install lands), so a non-https index URL
//!   is refused at [`PluginIndexClient`] construction. The wasm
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

/// Is `ip` routable to a public host? Refuses loopback, private,
/// link-local, unspecified, broadcast, multicast, CGNAT shared space,
/// benchmarking, and reserved ranges — including v4-mapped IPv6 forms.
fn ip_is_public(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                // is_shared/is_benchmarking/is_reserved are unstable —
                // the ranges inline: 0/8 this-network, 100.64/10 CGNAT,
                // 198.18/15 benchmarking, 240/4 reserved.
                || a == 0
                || (a == 100 && (b & 0xC0) == 64)
                || (a == 198 && (b & 0xFE) == 18)
                || (a & 0xF0) == 240)
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ip_is_public(std::net::IpAddr::V4(v4));
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_multicast())
        }
    }
}

/// A safe redirect target (sync checks): https, and not an IP literal
/// in non-public space. The url crate has already normalized
/// non-canonical IP spellings by this point, so `host_str()` parses
/// cleanly. A redirect can't substitute content (bytes are signature-/
/// sha256-verified), but it must not turn the fetcher into a blind
/// SSRF-GET against internal hosts either.
fn redirect_target_allowed(url: &reqwest::Url) -> bool {
    use std::net::IpAddr;
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    // host_str() keeps the brackets on IPv6 literals — strip them so
    // the IpAddr parse sees "[::1]" as "::1".
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    match host.parse::<IpAddr>() {
        Ok(ip) => ip_is_public(ip),
        // A DNS name — checked against its resolved addrs before
        // following (see redirect_host_resolves_public).
        Err(_) => true,
    }
}

/// DNS resolver for redirect hops: resolves via the system resolver
/// and refuses the answer unless EVERY addr is public (and at least
/// one exists) — a mixed public+private answer fails, it is never
/// filtered down to the public subset. Installed on the hop client as
/// reqwest's own resolver, the check runs AT connect time on the same
/// answer reqwest connects with, so a rebinding DNS server can't show
/// us a public answer and hand the connection a private one. Applies
/// only to redirects: the initial URL goes through the unfiltered
/// client (it's admin-configured or signed — self-hosted catalogs on
/// private networks stay reachable).
struct PublicDnsResolver;

impl reqwest::dns::Resolve for PublicDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            // Same getaddrinfo path reqwest's default resolver uses —
            // port 0 is fine, reqwest applies the URL's port after.
            let addrs: Vec<_> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addrs.is_empty() || addrs.iter().any(|a| !ip_is_public(a.ip())) {
                return Err("resolved to empty or non-public addresses".into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Fetch clients: `raw` for the initial request, `hop` for redirects —
/// it refuses hops whose DNS isn't all-public (PublicDnsResolver). Both
/// clients disable env proxies — a system proxy would resolve remotely
/// and defeat the hop gate; this path deliberately does not honor them.
fn fetch_clients() -> Result<(reqwest::Client, reqwest::Client), CapabilityError> {
    let build = |public_dns: bool| {
        let b = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
        let b = if public_dns {
            b.dns_resolver(PublicDnsResolver)
        } else {
            b
        };
        b.build()
    };
    Ok((
        build(false).map_err(|e| internal(format!("fetch client: {e}")))?,
        build(true).map_err(|e| internal(format!("fetch client: {e}")))?,
    ))
}

/// GET `url` following redirects manually — each hop is re-checked for
/// https + public-target (IP literals here, DNS at connect via
/// `PublicDnsResolver`) before it is followed, so no hop can downgrade
/// the scheme or aim the fetch at an internal host. The initial URL is
/// trusted as configured/signed (its content is integrity-pinned); only
/// redirect hops get the public-target gate. The caller wraps this +
/// body streaming in ONE deadline, so slow redirects can't multiply
/// what used to be a per-request budget.
async fn get_following(
    raw: &reqwest::Client,
    hop: &reqwest::Client,
    url: &str,
    what: &str,
) -> Result<reqwest::Response, CapabilityError> {
    let mut url = reqwest::Url::parse(url).map_err(|e| invalid(format!("{what} url: {e}")))?;
    if url.scheme() != "https" {
        return Err(invalid(format!(
            "{what} url is not https ({})",
            sanitized_url(url.as_str())
        )));
    }
    for n in 0..6 {
        let client = if n == 0 { raw } else { hop };
        let resp = client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| fetch_failed(what, e, url.as_str()))?;
        if !resp.status().is_redirection() {
            return resp
                .error_for_status()
                .map_err(|e| fetch_failed(what, e, url.as_str()));
        }
        if n == 5 {
            return Err(unavailable(format!("{what}: too many redirects")));
        }
        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| unavailable(format!("{what}: redirect without Location")))?;
        url = url
            .join(loc)
            .map_err(|e| invalid(format!("{what}: malformed redirect target: {e}")))?;
        if !redirect_target_allowed(&url) {
            return Err(unavailable(format!(
                "{what}: redirect to non-https or non-public URL refused"
            )));
        }
    }
    unreachable!("loop bounded by hop limit")
}

/// Prod fetch: GET `url` over HTTPS, ~30s total budget, 1 MiB cap.
pub struct HttpsIndexFetch;

#[async_trait]
impl IndexFetch for HttpsIndexFetch {
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, CapabilityError> {
        let (raw, hop) = fetch_clients()?;
        let whole = async {
            let mut resp = get_following(&raw, &hop, url, "plugin index").await?;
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
            Ok::<_, CapabilityError>(body)
        };
        tokio::time::timeout(INDEX_TIMEOUT, whole)
            .await
            .map_err(|_| {
                unavailable(format!(
                    "plugin index fetch exceeded {}s",
                    INDEX_TIMEOUT.as_secs()
                ))
            })?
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
        let (raw, hop) = fetch_clients()?;
        let whole = async {
            let mut resp = get_following(&raw, &hop, url, "plugin wasm download").await?;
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
            Ok::<_, CapabilityError>(file)
        };
        let mut file = tokio::time::timeout(WASM_TIMEOUT, whole)
            .await
            .map_err(|_| {
                unavailable(format!(
                    "plugin wasm download exceeded {}s",
                    WASM_TIMEOUT.as_secs()
                ))
            })??;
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
    /// release pubkey — the same trust root as `update.json`.
    ///
    /// `url` is https only and the check runs here, at construction:
    /// the catalog URL is a trust root (the verified index decides
    /// which wasm_url+sha256+sig an install lands), so a non-https
    /// index URL — loopback included — is `InvalidInput`, same as the
    /// `wasm_url` gate inside the verified index. A client that could
    /// be built on `http://` would fetch the trust root over plaintext.
    pub fn new(url: impl Into<String>) -> Result<Self, CapabilityError> {
        Self::with_fetch(url, Arc::new(HttpsIndexFetch), release_pubkey())
    }

    /// Custom fetch + trust root — the test seam (fixture indexes
    /// signed by fixture keys) and non-default catalog sources. The
    /// https gate applies here too: an injected fetch serves fixture
    /// bodies, but a non-https `url` still refuses — tests never need
    /// a real http index URL.
    pub fn with_fetch(
        url: impl Into<String>,
        fetch: Arc<dyn IndexFetch>,
        pubkey: VerifyingKey,
    ) -> Result<Self, CapabilityError> {
        let url = url.into();
        if !is_https_url(&url) {
            return Err(invalid("plugin_index_url must be https"));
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

/// Rescan-time recovery for a [`commit_staged`] swap interrupted by a
/// crash or kill — the in-process rollback only runs while the job is
/// alive, so a stopped process can strand the old pair at `.prev` or the
/// new sidecar at `.sig.part`. Reconciles every incomplete swap against
/// the commit order (sig.part write → wasm→prev → sig→prev_sig → new
/// wasm → sig.part→sig):
///
/// - `X.wasm` missing + `X.wasm.prev` present → crash before the new
///   bytes landed: restore the old pair.
/// - `X.wasm` present → commit landed (or never moved): delete the
///   stale `.wasm.prev`, and land a still-staged `.wasm.sig.part` when
///   the live `.wasm.sig` is missing (crash between the two renames) —
///   unless the wasm was just restored, since `.sig.part` belongs to the
///   new bytes and would only fail verification under the old ones.
/// - A leftover `.wasm.sig.prev` under live new bytes is deleted, not
///   restored — a stale sig can only fail verification and would flip a
///   working plugin to `signature_invalid` instead of plain unsigned.
pub async fn recover_staged_commits(plugins_dir: &Path) {
    let mut entries = match tokio::fs::read_dir(plugins_dir).await {
        Ok(entries) => entries,
        Err(_) => return,
    };
    let mut names = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        names.push(entry.file_name());
    }
    // Stems whose live wasm was just restored from `.prev` — a staged
    // `.sig.part` belongs to the NEW bytes and must not land on these.
    let mut restored = std::collections::HashSet::new();
    for name in &names {
        let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".wasm.prev")) else {
            continue;
        };
        let prev = plugins_dir.join(name);
        let wasm = plugins_dir.join(format!("{stem}.wasm"));
        if wasm.exists() {
            let _ = tokio::fs::remove_file(&prev).await;
            continue;
        }
        match tokio::fs::rename(&prev, &wasm).await {
            Ok(()) => {
                tracing::warn!(plugin = stem, "restored plugin wasm interrupted mid-update");
                restored.insert(stem.to_string());
                let prev_sig = plugins_dir.join(format!("{stem}.wasm.sig.prev"));
                if prev_sig.exists() {
                    let _ =
                        tokio::fs::rename(&prev_sig, plugins_dir.join(format!("{stem}.wasm.sig")))
                            .await;
                }
            }
            Err(e) => {
                tracing::warn!(path = %prev.display(), "cannot restore staged plugin backup: {e}");
            }
        }
    }
    for name in &names {
        let Some(n) = name.to_str() else { continue };
        if let Some(stem) = n.strip_suffix(".wasm.sig.part") {
            let part = plugins_dir.join(name);
            let wasm = plugins_dir.join(format!("{stem}.wasm"));
            let sig = plugins_dir.join(format!("{stem}.wasm.sig"));
            if wasm.exists() && !sig.exists() && !restored.contains(stem) {
                let _ = tokio::fs::rename(&part, &sig).await;
            } else {
                let _ = tokio::fs::remove_file(&part).await;
            }
        }
        if n.ends_with(".wasm.sig.prev") {
            let _ = tokio::fs::remove_file(plugins_dir.join(name)).await;
        }
    }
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

#[cfg(test)]
mod tests {
    use super::{PublicDnsResolver, ip_is_public, redirect_target_allowed};
    use reqwest::Url;
    use reqwest::dns::Resolve;

    #[tokio::test]
    async fn hop_resolver_filters_internal_addrs() {
        use std::str::FromStr as _;
        // "localhost" resolves only to loopback — every addr is dropped
        // and the resolution itself fails, so no connect is possible.
        let name = reqwest::dns::Name::from_str("localhost").unwrap();
        let res = PublicDnsResolver.resolve(name).await;
        assert!(res.is_err(), "localhost must not resolve to hop addrs");
    }

    #[test]
    fn ip_publicness() {
        use std::net::IpAddr;
        use std::str::FromStr as _;
        assert!(ip_is_public(IpAddr::from_str("1.1.1.1").unwrap()));
        for bad in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1", // CGNAT
            "198.18.0.1", // benchmarking
            "240.0.0.1",  // reserved
            "0.1.2.3",    // this-network
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:10.0.0.1", // v4-mapped private
        ] {
            assert!(
                !ip_is_public(IpAddr::from_str(bad).unwrap()),
                "{bad} must be non-public"
            );
        }
    }

    #[test]
    fn redirect_target_gate() {
        let ok = |u: &str| redirect_target_allowed(&Url::parse(u).unwrap());
        // https + public DNS name and public IP literals pass.
        assert!(ok("https://github.com/a/b"));
        assert!(ok("https://objects.githubusercontent.com/x"));
        assert!(ok("https://1.1.1.1/x"));
        // non-https never passes.
        assert!(!ok("http://github.com/a"));
        assert!(!ok("ftp://example.com/a"));
        // IP literals in internal space are refused, including the
        // non-canonical and v4-mapped spellings the url crate
        // normalizes before we see them.
        for u in [
            "https://127.0.0.1/x",
            "https://10.0.0.1/x",
            "https://172.16.0.1/x",
            "https://192.168.1.1/x",
            "https://169.254.169.254/latest/meta-data",
            "https://0.0.0.0/x",
            "https://0.1.2.3/x",
            "https://255.255.255.255/x",
            "https://224.0.0.1/x",
            "https://100.64.0.1/x", // CGNAT shared space
            "https://100.127.255.1/x",
            "https://198.18.0.1/x", // benchmarking
            "https://240.0.0.1/x",  // reserved
            "https://0x7f.0.0.1/x", // normalized to 127.0.0.1
            "https://[::1]/x",
            "https://[fe80::1]/x",
            "https://[fc00::1]/x",
            "https://[::ffff:10.0.0.1]/x", // v4-mapped private
            "https://[ff02::1]/x",
        ] {
            assert!(!ok(u), "{u} should be refused");
        }
    }
}

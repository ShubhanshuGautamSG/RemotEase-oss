//! Wasm plugin wiring: scan a plugins directory for `*.wasm`, evaluate
//! each manifest through the wasmtime [`PluginHost`], and — once the
//! consent gate passes — register its declared capabilities as
//! [`PluginCapability`] adapters on the registry.
//!
//! Consent model (M8): a plugin with a non-empty `required_caps` never
//! activates until a human grants consent keyed on `(plugin_id,
//! wasm_sha256)` — trust on first use, plus re-consent on any byte-level
//! change. Manifest evaluation under the fuel-capped,
//! host-functions-unavailable context is the only guest execution an
//! unconsented plugin ever gets; a plugin with empty `required_caps`
//! needs no consent (it can only declare capabilities, not reach back).
//!
//! Publisher signatures (M9): a `<name>.wasm.sig` sidecar attests
//! author identity — ed25519 over `b"remotease-plugin-v1\0" ||
//! wasm_bytes`, verified against the user-managed `publishers` trust
//! store. The trust path fails CLOSED: a present-but-unverifiable
//! sidecar (unparseable, untrusted publisher, bad signature) marks the
//! plugin `signature_invalid`, denied like a tombstone — never
//! activated until re-installed or the sidecar removed. A verified
//! signature only reports `verified_publisher`; it NEVER bypasses the
//! consent gate — `required_caps` still needs a human grant.
//!
//! [`PluginManager`] owns the shared host, the consent store, and the
//! activation state of every discovered module. Boot (`load_all`),
//! `plugin.consent`, and `plugin.revoke` all funnel through it, so every
//! path that can activate a plugin consults the same consent check and
//! revocation takes effect without a restart.
//!
//! [`load_dir`] is a legacy convenience wrapper kept for tests; the
//! production boot path constructs [`PluginManager`] directly in
//! `open_platform`. [`scan_dir`] backs `remotease plugins list` and
//! [`install`] backs `remotease plugins install`. A module that fails to
//! evaluate is logged and skipped — a bad plugin never aborts boot.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::RngCore as _;
use remotease_inventory::{
    Inventory, PluginConsent, PluginConsentStore, PublisherStore, sha256_hex, wasm_sha256,
};
use remotease_jobs::Jobs;
use remotease_platform_caps::plugin_admin::{PluginAdminBackend, PluginAdminEntry};
use remotease_plugin_abi::PluginManifest;
use remotease_plugins::{PlatformServices, PluginCapability, PluginHandle, PluginHost};
use remotease_registry::{Actor, CapabilityError, JobsHandle, Registry};
use remotease_web::PluginInfo;

/// `*.wasm` files under `plugins_dir`, sorted for deterministic load
/// order. Creates the directory when missing; an unwritable or unreadable
/// directory logs and yields an empty list.
async fn wasm_files(plugins_dir: &Path) -> Vec<PathBuf> {
    // Finish or undo a plugin install/update commit interrupted mid-swap
    // before scanning — a stranded `.wasm.prev` would otherwise erase the
    // plugin, and a staged `.wasm.sig.part` the new signature.
    remotease_platform_caps::plugin_registry::recover_staged_commits(plugins_dir).await;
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

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// The metadata `GET /api/plugins`, `plugin.list`, and `plugins list`
/// report for one discovered module. `sha` is the digest of the `.wasm`
/// bytes the manifest was evaluated from — the handle consent callers
/// bind their approval to.
fn info_of(
    manifest: &PluginManifest,
    sha: &str,
    consented: bool,
    awaiting_consent: bool,
) -> PluginInfo {
    PluginInfo {
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        wasm_sha256: sha.to_string(),
        capabilities: manifest
            .capabilities
            .iter()
            .map(|cap| cap.name.clone())
            .collect(),
        required_caps: manifest.required_caps.clone(),
        consented,
        awaiting_consent,
        // Filled by `mark_signature` — the sidecar check runs at scan
        // time, after this builder returns.
        verified_publisher: None,
        signature_invalid: false,
    }
}

/// Domain separator for plugin signatures — a `.sig` is only ever a
/// claim about these exact wasm bytes under this scheme version.
const SIG_DOMAIN: &[u8] = b"remotease-plugin-v1\0";

/// The message an ed25519 plugin signature covers: domain prefix +
/// wasm bytes, so a signature can never be transplanted onto a
/// different payload or protocol.
pub fn sig_message(wasm: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(SIG_DOMAIN.len() + wasm.len());
    message.extend_from_slice(SIG_DOMAIN);
    message.extend_from_slice(wasm);
    message
}

/// `<name>.wasm` → `<name>.wasm.sig` — the sidecar carrying the
/// plugin's claimed signature as `<publisher>:<base64-ed25519-sig>`.
pub fn signature_path(wasm_path: &Path) -> PathBuf {
    wasm_path.with_extension("wasm.sig")
}

/// Outcome of evaluating a plugin's `.wasm.sig` sidecar against the
/// publisher trust store. The trust path fails CLOSED: every read,
/// parse, lookup, or verification failure is `Invalid` — never a
/// warn-and-continue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SigVerdict {
    /// No sidecar — unsigned; normal consent rules apply.
    Unsigned,
    /// The sidecar claims this trusted publisher and verifies.
    Verified(String),
    /// A sidecar exists but cannot be trusted: unreadable, not
    /// `<publisher>:<base64-sig>`, the publisher is not in the trust
    /// store, or the signature does not match the bytes. Denied like a
    /// tombstone — consent cannot override it.
    Invalid,
}

/// Read `path` once and return `(bytes, sha256)` — the pair a scan
/// needs: the digest binds consent (and caches entries), the bytes back
/// the signature check. One file read serves both, so a signed plugin
/// does not pay a second read for the same content.
fn read_wasm(path: &Path) -> std::io::Result<(Vec<u8>, String)> {
    let bytes = std::fs::read(path)?;
    let sha = sha256_hex(&bytes);
    Ok((bytes, sha))
}

/// Verify `path`'s `.wasm.sig` sidecar against `wasm` — the SAME bytes
/// the scan hashed for the consent gate, so digest and signature can
/// never disagree. The wasm file is not re-read here; unsigned plugins
/// pay no sidecar read at all.
async fn sig_verdict(path: &Path, wasm: &[u8], publishers: &PublisherStore) -> SigVerdict {
    fn invalid(why: String) -> SigVerdict {
        tracing::warn!("plugin signature invalid: {why}");
        SigVerdict::Invalid
    }
    let content = match std::fs::read_to_string(signature_path(path)) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SigVerdict::Unsigned,
        Err(e) => {
            return invalid(format!("{}: sidecar unreadable: {e}", path.display()));
        }
    };
    let Some((publisher, sig_b64)) = content.trim().split_once(':') else {
        return invalid(format!(
            "{}: not '<publisher>:<base64-sig>'",
            path.display()
        ));
    };
    let publisher = publisher.trim();
    let sig = match B64
        .decode(sig_b64.trim())
        .ok()
        .and_then(|bytes| Signature::from_slice(&bytes).ok())
    {
        Some(sig) => sig,
        None => return invalid(format!("{}: bad base64 signature", path.display())),
    };
    let pubkey = match publishers.get(publisher).await {
        Ok(Some(p)) => p.pubkey,
        Ok(None) => {
            return invalid(format!(
                "{}: publisher '{publisher}' is not trusted",
                path.display()
            ));
        }
        Err(e) => {
            return invalid(format!("{}: publisher lookup failed: {e}", path.display()));
        }
    };
    let key = match decode_pubkey(&pubkey) {
        Ok(key) => key,
        Err(e) => {
            return invalid(format!(
                "{}: stored pubkey for '{publisher}' unreadable: {e}",
                path.display()
            ));
        }
    };
    match key.verify_strict(&sig_message(wasm), &sig) {
        Ok(()) => SigVerdict::Verified(publisher.to_string()),
        Err(_) => invalid(format!("{}: signature does not verify", path.display())),
    }
}

/// Stamp `info`'s signature fields from `verdict`. Verified carries the
/// publisher name; anything else leaves `verified_publisher` empty.
fn mark_signature(info: &mut PluginInfo, verdict: &SigVerdict) {
    info.verified_publisher = match verdict {
        SigVerdict::Verified(publisher) => Some(publisher.clone()),
        _ => None,
    };
    info.signature_invalid = matches!(verdict, SigVerdict::Invalid);
    if info.signature_invalid {
        // Denied, not merely unconsented — a grant cannot repair a bad
        // signature, so the plugin reports as neither consented nor
        // awaiting one. Every reporting path (load_all, scan_dir,
        // install's gated_info, discover) goes through this stamp so
        // they agree even when a consent row still matches the bytes.
        info.consented = false;
        info.awaiting_consent = false;
    }
}

/// A fresh publisher signing key (`plugins keygen`). The on-disk
/// keyfile stores only the 32-byte seed, base64-encoded.
pub fn keygen() -> SigningKey {
    let mut seed = [0u8; 32];
    rand::rng().fill_bytes(&mut seed);
    SigningKey::from_bytes(&seed)
}

/// Base64 of a verifying key — the encoding `plugins trust add`
/// accepts and `keygen` prints.
pub fn encode_pubkey(key: &VerifyingKey) -> String {
    B64.encode(key.to_bytes())
}

/// Decode a base64 32-byte verifying key as `plugins trust add` and
/// sidecar verification see it.
pub fn decode_pubkey(encoded: &str) -> Result<VerifyingKey> {
    let bytes = B64.decode(encoded.trim()).context("not base64")?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("not a 32-byte ed25519 key"))?;
    VerifyingKey::from_bytes(&bytes).context("not a valid ed25519 key")
}

/// Write a signing key's seed (base64, 0600 on unix) — the keyfile
/// format `plugins sign --key` reads. The secret never logs. Refuses to
/// overwrite: silently truncating an existing file could destroy a
/// publisher's only signing key, so `create_new` fails instead — remove
/// the file deliberately or pick a different `--out`.
pub fn write_key_file(key: &SigningKey, path: &Path) -> Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        // Owner-only at creation — a chmod after the secret lands
        // would leave a window (and an abandoned file, if the write
        // fails) where the seed is group/world-readable.
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow::anyhow!(
                "{} already exists — refusing to overwrite a key file",
                path.display()
            )
        } else {
            anyhow::anyhow!(e).context(format!("writing {}", path.display()))
        }
    })?;
    file.write_all(format!("{}\n", B64.encode(key.to_bytes())).as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        // Normalize to exactly 0600 — mode(0o600) above already keeps
        // the file from ever being more permissive, but a umask that
        // strips OWNER bits would otherwise leave it unreadable to the
        // owner too.
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod {}", path.display()))?;
    }
    Ok(())
}

/// Read a keyfile as `write_key_file` emits it.
pub fn read_key_file(path: &Path) -> Result<SigningKey> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("reading key file {}", path.display()))?;
    let bytes = B64
        .decode(content.trim())
        .with_context(|| format!("{}: not a base64 key file", path.display()))?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{}: not a 32-byte seed", path.display()))?;
    Ok(SigningKey::from_bytes(&seed))
}

/// `plugins sign`: write `<name>.wasm.sig` as
/// `<publisher>:<base64-sig>` over the domain-separated bytes. Returns
/// the sidecar path. The publisher name must satisfy the same rule the
/// trust store enforces — anything else would write a `.sig` that can
/// never parse or verify.
pub fn sign_plugin_file(wasm_path: &Path, publisher: &str, key: &SigningKey) -> Result<PathBuf> {
    remotease_inventory::validate_publisher_name(publisher)?;
    let wasm =
        std::fs::read(wasm_path).with_context(|| format!("reading {}", wasm_path.display()))?;
    let sig = key.sign(&sig_message(&wasm));
    let sig_path = signature_path(wasm_path);
    std::fs::write(
        &sig_path,
        format!("{publisher}:{}", B64.encode(sig.to_bytes())),
    )
    .with_context(|| format!("writing {}", sig_path.display()))?;
    Ok(sig_path)
}

/// Carry a `.sig` sidecar alongside an installed module — a signed
/// plugin keeps its verified-publisher identity through `install`.
/// Never removes: identical bytes keep an existing sidecar valid.
async fn copy_sig(source: &Path, dest: &Path) -> Result<()> {
    let src_sig = signature_path(source);
    let dest_sig = signature_path(dest);
    if src_sig == dest_sig {
        return Ok(());
    }
    if tokio::fs::try_exists(&src_sig).await? {
        tokio::fs::copy(&src_sig, &dest_sig)
            .await
            .with_context(|| format!("copying signature to {}", dest_sig.display()))?;
    }
    Ok(())
}

/// What the consent store says about this manifest + byte digest.
enum Gate {
    /// Activation allowed; `consented` is true when a consent row
    /// authorized it (always false for `required_caps`-free plugins —
    /// nothing needed consenting).
    Active { consented: bool },
    /// Non-empty `required_caps` without a matching
    /// `(plugin_id, wasm_sha256)` consent row — or a revoked tombstone
    /// — manifest only.
    Awaiting,
}

/// The consent gate every activation path runs through. A consent row
/// matches only when its digest equals the plugin's CURRENT bytes — a
/// tampered or upgraded `.wasm` falls back to `Awaiting`. A revoked
/// tombstone denies activation for every plugin class — including ones
/// whose empty `required_caps` never needed consent — until a fresh
/// grant clears it.
fn gate(required_caps: &[String], consent: Option<&PluginConsent>, sha: &str) -> Gate {
    if let Some(c) = consent
        && c.revoked
    {
        return Gate::Awaiting;
    }
    if required_caps.is_empty() {
        return Gate::Active { consented: false };
    }
    match consent {
        Some(c) if c.wasm_sha256 == sha => Gate::Active { consented: true },
        _ => Gate::Awaiting,
    }
}

/// Discovery record for one plugin id — activated or awaiting consent.
struct PluginEntry {
    path: PathBuf,
    /// Digest of the `.wasm` bytes behind the current `active` state —
    /// lets a rescan skip re-activation when nothing changed.
    sha: String,
    /// Its capability adapters are currently on the registry.
    active: bool,
    /// Last reported manifest/consent state, published to `live_list`.
    info: PluginInfo,
}

/// Consent-gated plugin lifecycle: every activation path — boot
/// [`Self::load_all`], [`Self::consent`], runtime rescan — consults the
/// consent store, and [`Self::revoke`] deactivates without a restart.
pub struct PluginManager {
    registry: Registry,
    inventory: Inventory,
    jobs: Arc<dyn JobsHandle>,
    plugins_dir: PathBuf,
    consents: PluginConsentStore,
    /// `None` when the wasmtime engine failed to build — scans report
    /// nothing and consent/revoke error cleanly.
    host: Option<Arc<PluginHost>>,
    /// plugin id → discovery record for every manifest ever seen under
    /// `plugins_dir` (present or since-deleted alike until a rescan).
    entries: tokio::sync::Mutex<HashMap<String, PluginEntry>>,
    /// The list `GET /api/plugins` serves — kept in sync by every
    /// load_all/consent/revoke so the REST surface reports current
    /// consent state, not the boot snapshot. `None` on CLI/test paths.
    live_list: Option<Arc<tokio::sync::RwLock<Vec<PluginInfo>>>>,
}

impl PluginManager {
    pub fn new(
        registry: Registry,
        inventory: Inventory,
        jobs: Arc<dyn JobsHandle>,
        plugins_dir: PathBuf,
        consents: PluginConsentStore,
    ) -> Self {
        Self {
            registry,
            inventory,
            jobs,
            plugins_dir,
            consents,
            host: new_host(),
            entries: tokio::sync::Mutex::new(HashMap::new()),
            live_list: None,
        }
    }

    /// Point the manager at the live plugin list `GET /api/plugins`
    /// serves so consent/revoke/rescan updates reach REST callers.
    pub fn with_live_list(mut self, live_list: Arc<tokio::sync::RwLock<Vec<PluginInfo>>>) -> Self {
        self.live_list = Some(live_list);
        self
    }

    /// Replace the shared live list after a full rescan.
    async fn publish(&self, infos: Vec<PluginInfo>) {
        if let Some(live) = &self.live_list {
            *live.write().await = infos;
        }
    }

    /// Upsert one entry into the shared live list after a single-plugin
    /// state change (consent/revoke).
    async fn publish_entry(&self, info: PluginInfo) {
        if let Some(live) = &self.live_list {
            let mut list = live.write().await;
            match list.iter_mut().find(|p| p.id == info.id) {
                Some(p) => *p = info,
                None => list.push(info),
            }
        }
    }

    /// Scan `plugins_dir`, evaluate every `*.wasm` manifest, and apply
    /// the consent gate: activate what may run, hold back (or pull) what
    /// may not. Idempotent — boot, `plugin.list`, and any future
    /// `plugins reload` all run the same pass, and re-running it after a
    /// tampered `.wasm` deactivates the stale incarnation.
    ///
    /// One [`PluginHost`] serves every plugin so capability-name
    /// conflicts between plugins are caught at load. A plugin may not
    /// shadow a name already on the registry (a native capability or an
    /// earlier plugin): `register` would silently replace it and let the
    /// plugin intercept `cap_call` payloads bound for the real
    /// capability, so such a module is refused wholesale.
    pub async fn load_all(&self) -> Vec<PluginInfo> {
        let Some(host) = self.host.clone() else {
            return Vec::new();
        };
        let mut infos = Vec::new();
        let mut seen_ids = HashSet::new();
        // path → the plugin id it resolved to this scan. Cleanup below
        // deactivates every recorded entry whose path no longer resolves
        // to ITS id — covering deleted files, unreadable or invalid
        // `.wasm`s, and a file replaced by a module declaring a
        // different id.
        let mut resolved: HashMap<PathBuf, String> = HashMap::new();
        for path in wasm_files(&self.plugins_dir).await {
            let (wasm, sha) = match read_wasm(&path) {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::error!(path = %path.display(), "plugin unreadable: {e}");
                    continue;
                }
            };
            // Same bytes at an already-scanned path → the manifest is
            // byte-identical, so guest evaluation is skipped and the
            // recorded manifest reused. Among other things this means a
            // revoked plugin's init/manifest code never runs on rescan.
            let cached = {
                let entries = self.entries.lock().await;
                entries
                    .values()
                    .find(|e| e.path == path && e.sha == sha)
                    .map(|e| (e.info.id.clone(), e.info.clone()))
            };
            // `manifest` is Some only when guest evaluation ran — the
            // cached path carries the previously recorded info instead.
            let (id, mut info, manifest) = match cached {
                Some((id, info)) => (id, info, None),
                None => {
                    // Manifest eval is the ONLY guest execution an
                    // unconsented plugin gets — the gate below runs
                    // before any `host.load`.
                    match host.manifest(&path).await {
                        Ok(manifest) => {
                            let info = info_of(&manifest, &sha, false, false);
                            (manifest.id.clone(), info, Some(manifest))
                        }
                        Err(e) => {
                            tracing::error!(
                                path = %path.display(),
                                "plugin failed to load: {e}"
                            );
                            continue;
                        }
                    }
                }
            };
            if !seen_ids.insert(id.clone()) {
                tracing::error!(
                    plugin = %id,
                    path = %path.display(),
                    "plugin id already provided by another .wasm; skipped"
                );
                continue;
            }
            resolved.insert(path.clone(), id.clone());
            // A file replaced by a module declaring a DIFFERENT id leaves
            // the old id's entry pointing at this path — drop that
            // incarnation now so its adapters cannot shadow (or collide
            // with) this scan's dup-check.
            let zombies: Vec<String> = {
                let entries = self.entries.lock().await;
                entries
                    .iter()
                    .filter(|(eid, e)| **eid != id && e.path == path)
                    .map(|(eid, _)| eid.clone())
                    .collect()
            };
            for zombie in zombies {
                self.entries.lock().await.remove(&zombie);
                self.deactivate(&zombie).await;
            }
            // The signature check runs on EVERY scan — never from the
            // entry cache — because the `.sig` sidecar can change
            // without the wasm bytes changing. An invalid signature is
            // denied exactly like a tombstone: the plugin never
            // activates and consent cannot override it (`consent`
            // refuses it too). A verified signature only attests author
            // identity — the consent gate still decides activation.
            let verdict = sig_verdict(&path, &wasm, &self.consents.publishers()).await;
            mark_signature(&mut info, &verdict);
            // Fail closed: an unreadable consent store means no consent.
            let consent = match self.consents.get(&id).await {
                Ok(consent) => consent,
                Err(e) => {
                    tracing::error!(plugin = %id, "consent lookup failed: {e}");
                    None
                }
            };
            let gated = if info.signature_invalid {
                Gate::Awaiting
            } else {
                gate(&info.required_caps, consent.as_ref(), &sha)
            };
            let active = match gated {
                Gate::Awaiting => {
                    // Consent withdrawn, bytes changed, or the signature
                    // failed — pull any stale incarnation so its
                    // capabilities cannot keep serving. A signature-
                    // invalid plugin is denied, not merely unconsented,
                    // so it does not read as awaiting a grant.
                    self.deactivate(&id).await;
                    info.consented = false;
                    info.awaiting_consent = !info.signature_invalid;
                    false
                }
                Gate::Active { consented } => {
                    info.consented = consented;
                    info.awaiting_consent = false;
                    // Skip re-activation when the recorded entry already
                    // serves these exact bytes — keeps `plugin.list` (a
                    // read endpoint) from cycling every active plugin
                    // through an unregister/register window.
                    let unchanged = self
                        .entries
                        .lock()
                        .await
                        .get(&id)
                        .is_some_and(|e| e.active && e.sha == sha);
                    if unchanged {
                        true
                    } else {
                        // Cached path skipped manifest eval — re-evaluate
                        // only on the (rare) transition into active.
                        let manifest = match manifest {
                            Some(manifest) => manifest,
                            None => match host.manifest(&path).await {
                                Ok(manifest) => manifest,
                                Err(e) => {
                                    tracing::error!(
                                        path = %path.display(),
                                        "plugin failed to load: {e}"
                                    );
                                    continue;
                                }
                            },
                        };
                        match self.activate(&path, &manifest, &sha).await {
                            Ok(()) => true,
                            Err(e) => {
                                // Refused (shadowing, bad instantiation):
                                // logged and skipped entirely — it never
                                // reaches the reported plugin list,
                                // matching pre-M8 boot.
                                tracing::error!(
                                    plugin = %id,
                                    path = %path.display(),
                                    "plugin activation failed: {e:#}"
                                );
                                if let Some(entry) = self.entries.lock().await.get_mut(&id) {
                                    entry.active = false;
                                }
                                continue;
                            }
                        }
                    }
                }
            };
            self.entries.lock().await.insert(
                id.clone(),
                PluginEntry {
                    path,
                    sha,
                    active,
                    info: info.clone(),
                },
            );
            infos.push(info);
        }
        // An entry whose path no longer resolves to its id — deleted
        // file, unreadable or invalid `.wasm`, or replaced by a module
        // declaring a different id — is deactivated and dropped: a
        // plugin whose install is gone must not keep serving.
        let gone: Vec<String> = {
            let mut entries = self.entries.lock().await;
            let gone: Vec<String> = entries
                .iter()
                .filter(|(id, e)| resolved.get(&e.path) != Some(*id))
                .map(|(id, _)| id.clone())
                .collect();
            for id in &gone {
                entries.remove(id);
            }
            gone
        };
        for id in gone {
            self.deactivate(&id).await;
        }
        self.publish(infos.clone()).await;
        infos
    }

    /// Load `manifest`'s module at `path` into the shared host and
    /// register its capability adapters. Caller must have passed the
    /// consent gate already — `expected_sha` is the digest the gate
    /// approved; the file is re-hashed immediately before load so bytes
    /// swapped between the gate read and now do not activate under a
    /// consent bound to different content. (A residual window remains
    /// between this check and `Module::from_file` — it requires local
    /// write access to `plugins_dir`, which already permits replacing
    /// the binary outright.)
    async fn activate(
        &self,
        path: &Path,
        manifest: &PluginManifest,
        expected_sha: &str,
    ) -> Result<()> {
        let Some(host) = self.host.clone() else {
            anyhow::bail!("plugin host unavailable");
        };
        // Drop any previous incarnation of this plugin first, so the
        // registry dup-check below only sees OTHER providers' names.
        self.deactivate(&manifest.id).await;
        let metas = self.registry.list(&Actor::Human);
        let registered: HashSet<&str> = metas.iter().map(|meta| meta.name.as_str()).collect();
        if let Some(dup) = manifest
            .capabilities
            .iter()
            .find(|cap| registered.contains(cap.name.as_str()))
        {
            anyhow::bail!(
                "plugin {} declares an already-registered capability {}",
                manifest.id,
                dup.name
            );
        }
        let current = wasm_sha256(path).with_context(|| format!("reading {}", path.display()))?;
        if current != expected_sha {
            anyhow::bail!(
                "plugin {} changed on disk between gate check and load — refusing to activate",
                manifest.id
            );
        }
        let handle = host.load(path).await?;
        // Plugin job submissions ride the same durable runner — via the
        // detached handle the manager holds, so services held inside the
        // runner never keep it alive.
        let services = Arc::new(PlatformServices::new(
            self.registry.clone(),
            self.inventory.clone(),
            handle.manifest.clone(),
            Arc::clone(&host),
            Arc::clone(&self.jobs),
        ));
        for cap in PluginCapability::adapters(&handle, &host, &services) {
            self.registry.register(cap);
        }
        tracing::info!(plugin = %handle.id, path = %path.display(), "plugin activated");
        Ok(())
    }

    /// Unload `plugin_id` from the host and remove its capability
    /// adapters from the registry. No-op for a plugin that was never
    /// activated.
    async fn deactivate(&self, plugin_id: &str) {
        if let Some(host) = &self.host {
            host.unload(plugin_id).await;
        }
        let removed = self.registry.unregister_by_plugin(plugin_id);
        if removed > 0 {
            tracing::info!(
                plugin = plugin_id,
                removed,
                "plugin capabilities unregistered"
            );
        }
    }

    /// Locate `plugin_id`'s `.wasm` for a caller that bypassed a prior
    /// scan (a plugin installed while the server was running). Records
    /// the discovery so later scans and reports agree.
    async fn discover(&self, plugin_id: &str) -> Result<PathBuf, CapabilityError> {
        let Some(host) = self.host.clone() else {
            return Err(CapabilityError::NotFound(format!(
                "plugin {plugin_id} is not installed"
            )));
        };
        for path in wasm_files(&self.plugins_dir).await {
            let Ok(manifest) = host.manifest(&path).await else {
                continue;
            };
            if manifest.id == plugin_id {
                let (wasm, sha) = read_wasm(&path).unwrap_or_default();
                let mut info = info_of(&manifest, &sha, false, !manifest.required_caps.is_empty());
                let verdict = sig_verdict(&path, &wasm, &self.consents.publishers()).await;
                mark_signature(&mut info, &verdict);
                self.entries.lock().await.insert(
                    plugin_id.to_string(),
                    PluginEntry {
                        path: path.clone(),
                        sha: sha.clone(),
                        active: false,
                        info,
                    },
                );
                return Ok(path);
            }
        }
        Err(CapabilityError::NotFound(format!(
            "plugin {plugin_id} is not installed"
        )))
    }

    /// Record consent for `plugin_id` — keyed on the wasm bytes present
    /// at grant time — and activate the plugin. `granted_by` is the
    /// calling actor's string (`plugin.consent` is `human_only`, so in
    /// practice `human`). `expected_sha`, when given, must equal the
    /// file's current digest — it is the sha the approver reviewed in a
    /// `plugin.list` row, so a file swapped after listing is refused
    /// instead of gaining capabilities nobody saw.
    pub async fn consent(
        &self,
        plugin_id: &str,
        granted_by: &str,
        expected_sha: Option<&str>,
    ) -> Result<PluginInfo, CapabilityError> {
        let Some(host) = self.host.clone() else {
            return Err(CapabilityError::Internal(
                "plugin host unavailable".to_string(),
            ));
        };
        let path = match self
            .entries
            .lock()
            .await
            .get(plugin_id)
            .map(|e| e.path.clone())
        {
            Some(path) => path,
            None => self.discover(plugin_id).await?,
        };
        // Digest and manifest are read at grant time — consent binds to
        // the bytes being approved right now, not a boot-time reading.
        let (wasm, sha) = read_wasm(&path)
            .map_err(|e| CapabilityError::Internal(format!("reading {}: {e}", path.display())))?;
        if let Some(expected) = expected_sha
            && expected != sha
        {
            return Err(CapabilityError::InvalidInput(format!(
                "plugin {plugin_id} changed on disk since it was listed — refresh and re-review before consenting"
            )));
        }
        // A signature-invalid plugin is denied like a tombstone —
        // consent can never override the failed trust path.
        let verdict = sig_verdict(&path, &wasm, &self.consents.publishers()).await;
        if verdict == SigVerdict::Invalid {
            return Err(CapabilityError::InvalidInput(format!(
                "plugin {plugin_id} has an invalid signature — re-install it or remove the .sig sidecar"
            )));
        }
        let manifest = host
            .manifest(&path)
            .await
            .map_err(|e| CapabilityError::Internal(format!("{}: {e}", path.display())))?;
        self.consents
            .grant(&PluginConsent {
                // The manifest's own id is the consent key — a swapped
                // file under a known name cannot borrow another grant.
                plugin_id: manifest.id.clone(),
                wasm_sha256: sha.clone(),
                caps_json: serde_json::to_string(&manifest.required_caps)
                    .map_err(|e| CapabilityError::Internal(e.to_string()))?,
                granted_at: now_unix(),
                granted_by: granted_by.to_string(),
                revoked: false,
            })
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))?;
        self.activate(&path, &manifest, &sha)
            .await
            .map_err(|e| CapabilityError::Internal(format!("{e:#}")))?;
        let mut info = info_of(&manifest, &sha, !manifest.required_caps.is_empty(), false);
        mark_signature(&mut info, &verdict);
        self.entries.lock().await.insert(
            manifest.id.clone(),
            PluginEntry {
                path,
                sha,
                active: true,
                info: info.clone(),
            },
        );
        self.publish_entry(info.clone()).await;
        Ok(info)
    }

    /// Tombstone `plugin_id`'s consent and deactivate it without a
    /// restart — its capability adapters leave the registry so
    /// subsequent calls 404, and the tombstone keeps rescans from
    /// re-activating it (including plugins whose empty `required_caps`
    /// never held a grant) until a fresh consent clears it.
    pub async fn revoke(&self, plugin_id: &str, revoked_by: &str) -> Result<(), CapabilityError> {
        let known = {
            let mut entries = self.entries.lock().await;
            match entries.get_mut(plugin_id) {
                Some(e) => {
                    e.active = false;
                    e.info.consented = false;
                    e.info.awaiting_consent = true;
                    Some(e.info.clone())
                }
                None => None,
            }
        };
        let had_row = self
            .consents
            .get(plugin_id)
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))?
            .is_some();
        if !had_row && known.is_none() {
            return Err(CapabilityError::NotFound(format!(
                "plugin {plugin_id} is not installed"
            )));
        }
        self.consents
            .revoke(plugin_id, revoked_by, now_unix())
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))?;
        self.deactivate(plugin_id).await;
        if let Some(info) = known {
            self.publish_entry(info).await;
        }
        tracing::info!(plugin = plugin_id, "plugin consent revoked");
        Ok(())
    }
}

/// `plugin_registry`'s distribution surface drives the same manager:
/// `plugins()` doubles as the post-install rescan (`plugin.list`'s
/// contract already allows rescanning), and `plugins_dir()` is where
/// staged `<id>.wasm` / `<id>.wasm.sig` bytes land.
#[async_trait::async_trait]
impl remotease_platform_caps::plugin_registry::PluginRegistryBackend for PluginManager {
    async fn plugins(&self) -> Vec<PluginAdminEntry> {
        <Self as PluginAdminBackend>::plugins(self).await
    }

    fn plugins_dir(&self) -> PathBuf {
        self.plugins_dir.clone()
    }

    async fn manifest_id(&self, wasm_path: &std::path::Path) -> Result<String, CapabilityError> {
        match &self.host {
            Some(host) => host.manifest(wasm_path).await.map(|m| m.id).map_err(|e| {
                CapabilityError::Internal(format!(
                    "evaluate staged wasm {}: {e}",
                    wasm_path.display()
                ))
            }),
            // No engine — the platform can't evaluate these bytes at
            // all, so refuse rather than land a wasm it would never
            // activate anyway.
            None => Err(CapabilityError::Internal(
                "plugin host unavailable — cannot evaluate staged wasm".into(),
            )),
        }
    }
}

/// The `plugin.*` capabilities are thin adapters over the manager.
#[async_trait::async_trait]
impl PluginAdminBackend for PluginManager {
    async fn plugins(&self) -> Vec<PluginAdminEntry> {
        // Rescanning keeps `plugin.list` honest: runtime installs appear
        // and tampered bytes deactivate before the next call reports.
        self.load_all().await.iter().map(entry_of).collect()
    }

    async fn consent(
        &self,
        plugin_id: &str,
        granted_by: &str,
        expected_sha: Option<&str>,
    ) -> Result<PluginAdminEntry, CapabilityError> {
        Ok(entry_of(
            &PluginManager::consent(self, plugin_id, granted_by, expected_sha).await?,
        ))
    }

    async fn revoke(&self, plugin_id: &str, revoked_by: &str) -> Result<(), CapabilityError> {
        PluginManager::revoke(self, plugin_id, revoked_by).await
    }
}

fn entry_of(info: &PluginInfo) -> PluginAdminEntry {
    PluginAdminEntry {
        id: info.id.clone(),
        name: info.name.clone(),
        version: info.version.clone(),
        wasm_sha256: info.wasm_sha256.clone(),
        capabilities: info.capabilities.clone(),
        required_caps: info.required_caps.clone(),
        consented: info.consented,
        verified_publisher: info.verified_publisher.clone(),
        signature_invalid: info.signature_invalid,
        awaiting_consent: info.awaiting_consent,
    }
}

/// Legacy wrapper: one-off `PluginManager` scan+activate over
/// `plugins_dir`, gated on the consent store. Kept for tests —
/// production boot uses `open_platform`'s long-lived manager so
/// consent/revoke can act without a rescan. Returns the metadata list
/// the API and CLI report.
///
/// Any module that fails to evaluate — malformed bytes, wrong ABI,
/// duplicate id or capability — is logged and skipped; boot continues.
pub async fn load_dir(
    registry: &Registry,
    inventory: &Inventory,
    jobs: &Jobs,
    plugins_dir: &Path,
    consents: &PluginConsentStore,
) -> Vec<PluginInfo> {
    PluginManager::new(
        registry.clone(),
        inventory.clone(),
        Arc::new(jobs.detached()),
        plugins_dir.to_path_buf(),
        consents.clone(),
    )
    .load_all()
    .await
}

/// `remotease plugins list`: evaluate every plugin under `plugins_dir`
/// for its manifest plus consent state — the same validation boot
/// applies, without registering anything. Load failures are logged and
/// skipped, matching boot.
pub async fn scan_dir(plugins_dir: &Path, consents: &PluginConsentStore) -> Vec<PluginInfo> {
    let Some(host) = new_host() else {
        return Vec::new();
    };
    let mut infos = Vec::new();
    for path in wasm_files(plugins_dir).await {
        let (wasm, sha) = match read_wasm(&path) {
            Ok(pair) => pair,
            Err(e) => {
                tracing::error!(path = %path.display(), "plugin unreadable: {e}");
                continue;
            }
        };
        match host.manifest(&path).await {
            Ok(manifest) => {
                let consent = consents.get(&manifest.id).await.unwrap_or_else(|e| {
                    tracing::error!(plugin = %manifest.id, "consent lookup failed: {e}");
                    None
                });
                let mut info = match gate(&manifest.required_caps, consent.as_ref(), &sha) {
                    Gate::Awaiting => info_of(&manifest, &sha, false, true),
                    Gate::Active { consented } => info_of(&manifest, &sha, consented, false),
                };
                let verdict = sig_verdict(&path, &wasm, &consents.publishers()).await;
                mark_signature(&mut info, &verdict);
                infos.push(info);
            }
            Err(e) => tracing::error!(path = %path.display(), "plugin failed to load: {e}"),
        }
    }
    infos
}

/// `remotease plugins install <path.wasm>`: validate `source` by loading
/// it alongside the already-installed set, then copy it into
/// `plugins_dir`. Install ≠ activate: the reported `PluginInfo` carries
/// the consent state the copied bytes would get at the next scan, so a
/// plugin with non-empty `required_caps` reports `awaiting_consent`
/// until a human grants it.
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
    consents: &PluginConsentStore,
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

    /// The consent state the installed bytes would get at the next scan.
    async fn gated_info(
        handle: &PluginHandle,
        sha_path: &Path,
        consents: &PluginConsentStore,
    ) -> Result<PluginInfo> {
        let (wasm, sha) =
            read_wasm(sha_path).with_context(|| format!("hashing {}", sha_path.display()))?;
        let consent = consents
            .get(&handle.manifest.id)
            .await
            .context("reading plugin consents")?;
        let mut info = match gate(&handle.manifest.required_caps, consent.as_ref(), &sha) {
            Gate::Awaiting => info_of(&handle.manifest, &sha, false, true),
            Gate::Active { consented } => info_of(&handle.manifest, &sha, consented, false),
        };
        let verdict = sig_verdict(sha_path, &wasm, &consents.publishers()).await;
        mark_signature(&mut info, &verdict);
        Ok(info)
    }

    if dest_exists {
        if same_file || tokio::fs::read(&dest).await? == tokio::fs::read(source).await? {
            // Already installed — nothing to copy. The `.sig` still
            // travels when the source carries one.
            copy_sig(source, &dest).await?;
            return gated_info(&handle, &dest, consents).await;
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
    copy_sig(source, &dest).await?;
    gated_info(&handle, &dest, consents).await
}

//! `plugins-index` schema + verifier — the signed plugin catalog.
//!
//! The catalog (`plugins-index.json`) is a JSON document listing
//! installable plugins: `{generated_at, entries: [...], signature}`
//! where `signature` is `"<release-key-id>:<base64-ed25519>"` over
//! `b"remotease-plugin-index-v1\0" ||` the canonical JSON of
//! `generated_at` + `entries`. It is signed with the SAME release key
//! as `update.json` — see [`crate::update`] — but under its own domain
//! so a signature can never be transplanted between protocols.
//!
//! Verification runs BEFORE any field is trusted, and entry-field
//! validation runs before the index is returned: an unparseable
//! document, a missing/malformed signature, a signature that does not
//! verify, or an invalid entry field are all `InvalidInput` — there is
//! no partial-trust fallback.
//!
//! Index trust (the release key) is orthogonal to publisher trust (the
//! per-publisher keys in the `publishers` store): an entry's `sig`
//! sidecar is verified against the publisher's own key at install
//! time, so a catalog plugin can still land `unsigned` or
//! `signature_invalid` when its publisher is not trusted locally.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, VerifyingKey};
use remotease_registry::CapabilityError;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Domain separator for plugin-index signatures — distinct from both
/// plugin sidecars (`remotease-plugin-v1`) and release manifests
/// (`remotease-release-v1`) so a signature can never be transplanted
/// across protocols.
pub const INDEX_SIG_DOMAIN: &[u8] = b"remotease-plugin-index-v1\0";

/// One installable plugin as the catalog lists it. The index is a
/// pointer, not a store: `wasm_url` fetches the bytes, `wasm_sha256`
/// pins them, and `sig` is the publisher-signed sidecar verified
/// against the local `publishers` trust store at install time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginIndexEntry {
    /// `^[a-z0-9][a-z0-9-]*$` — the plugin's stable identity; also the
    /// `<id>.wasm` / `<id>.wasm.sig` filename stem on disk.
    pub id: String,
    pub name: String,
    /// Strict semver (`x.y.z`, optional `-pre`/`+build`).
    pub version: String,
    /// Publisher name — must satisfy
    /// [`remotease_inventory::validate_publisher_name`] so it can
    /// round-trip through `<publisher>:<base64-sig>` sidecars.
    pub publisher: String,
    /// HTTPS only — the catalog can never redirect an install to a
    /// plaintext fetch.
    pub wasm_url: String,
    /// Lowercase/uppercase hex sha256 of the wasm bytes — checked
    /// before any byte lands in `plugins/`.
    pub wasm_sha256: String,
    /// `<publisher>:<base64-sig>` — same wire format as the
    /// `<id>.wasm.sig` sidecar; empty when the plugin ships unsigned.
    pub sig: String,
    /// `remotease-plugin-abi` ABI revision the guest was built against.
    pub abi: u32,
    /// Capability names the plugin may reach through `cap_call` —
    /// informational here; consent decides execution at install time.
    pub required_caps: Vec<String>,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
}

/// The fetched catalog. `signature` is `"<release-key-id>:<base64-ed25519>"`.
/// Fields are parsed to find the signature, but NOTHING in them is
/// trusted until [`verify_index`] passes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginIndex {
    /// Unix seconds the catalog was generated at.
    pub generated_at: i64,
    pub entries: Vec<PluginIndexEntry>,
    /// `"<release-key-id>:<base64-ed25519>"` over [`index_sig_message`].
    pub signature: String,
}

fn invalid(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::InvalidInput(msg.into())
}

/// The canonical signing bytes: the index minus `signature`, as compact
/// JSON with every object's keys byte-sorted. `serde_json`'s `Map` is a
/// `BTreeMap`, so re-serializing the parsed `generated_at` + `entries`
/// fields is canonical regardless of the document's field order — the
/// index tooling signs exactly this byte form.
pub fn canonical_index_json(generated_at: i64, entries: &[PluginIndexEntry]) -> String {
    serde_json::to_string(&json!({
        "generated_at": generated_at,
        "entries": entries,
    }))
    .expect("index fields always serialize")
}

/// `INDEX_SIG_DOMAIN || canonical_index_json(...)` — the exact bytes a
/// plugin-index signature covers.
pub fn index_sig_message(generated_at: i64, entries: &[PluginIndexEntry]) -> Vec<u8> {
    let canonical = canonical_index_json(generated_at, entries);
    let mut message = Vec::with_capacity(INDEX_SIG_DOMAIN.len() + canonical.len());
    message.extend_from_slice(INDEX_SIG_DOMAIN);
    message.extend_from_slice(canonical.as_bytes());
    message
}

/// `^[a-z0-9][a-z0-9-]*$` — enforced without a regex dependency.
fn valid_plugin_id(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// 64 hex chars — the digest form `wasm_sha256` must carry.
fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// `https://` only, with a non-empty authority — the scheme check is
/// the security property (no plaintext fetch); deeper URL parsing is
/// the fetcher's job. Shared with `plugin_registry`, which applies the
/// same gate to the configured catalog URL itself.
pub(crate) fn is_https_url(s: &str) -> bool {
    s.strip_prefix("https://").is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| !c.is_whitespace() && !c.is_control())
    })
}

/// Every entry field is checked before the verified index is returned —
/// a release-key signature attests the catalog, not that its contents
/// are well-formed.
fn validate_entry(entry: &PluginIndexEntry) -> Result<(), CapabilityError> {
    if !valid_plugin_id(&entry.id) {
        return Err(invalid(format!(
            "plugin index entry id {:?} is not [a-z0-9][a-z0-9-]*",
            entry.id
        )));
    }
    if semver::Version::parse(&entry.version).is_err() {
        return Err(invalid(format!(
            "plugin index entry {:?} version is not semver",
            entry.id
        )));
    }
    if !is_sha256_hex(&entry.wasm_sha256) {
        return Err(invalid(format!(
            "plugin index entry {:?} wasm_sha256 is not 64 hex chars",
            entry.id
        )));
    }
    remotease_inventory::validate_publisher_name(&entry.publisher).map_err(|_| {
        invalid(format!(
            "plugin index entry {:?} publisher name is invalid",
            entry.id
        ))
    })?;
    if !is_https_url(&entry.wasm_url) {
        return Err(invalid(format!(
            "plugin index entry {:?} wasm_url is not https",
            entry.id
        )));
    }
    Ok(())
}

/// Parse `bytes` and verify `signature` under `pubkey` BEFORE any field
/// is trusted. Fail closed at every step: unparseable JSON, a
/// missing/malformed signature, a signature that does not verify, or an
/// invalid entry field are all `InvalidInput` — the index's claims are
/// never reported.
pub fn verify_index(bytes: &[u8], pubkey: &VerifyingKey) -> Result<PluginIndex, CapabilityError> {
    let index: PluginIndex = serde_json::from_slice(bytes)
        .map_err(|_| invalid("plugin index is not the expected JSON shape"))?;
    let sig = index
        .signature
        .split_once(':')
        .filter(|(key_id, _)| !key_id.is_empty())
        .and_then(|(_, b64)| {
            B64.decode(b64.trim())
                .ok()
                .and_then(|bytes| Signature::from_slice(&bytes).ok())
        })
        .ok_or_else(|| invalid("plugin index signature is not <key-id>:<base64-ed25519>"))?;
    // Signature gate: nothing in the index is trusted until this
    // returns Ok — a forged index errors here, unsigned.
    pubkey
        .verify_strict(&index_sig_message(index.generated_at, &index.entries), &sig)
        .map_err(|_| invalid("plugin index signature does not verify"))?;
    for entry in &index.entries {
        validate_entry(entry)?;
    }
    Ok(index)
}

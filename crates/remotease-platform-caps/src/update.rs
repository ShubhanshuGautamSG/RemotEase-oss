//! `update.check` + `remotease update` — the signed release-manifest
//! check and the unix self-replace that consumes it.
//!
//! Every release publishes `update.json` next to the artifacts:
//! `{version, tag, sha256sums: {name: sha}, signature}` where
//! `signature` is ed25519 over `b"remotease-release-v1\0" ||` the
//! canonical manifest text (see [`manifest_text`] — `version`, `tag`,
//! then the sorted `SHA256SUMS` lines `scripts/release-manifest.sh`
//! emits and signs, so a swapped version or tag invalidates the
//! signature too). Verification runs against the committed
//! [`RELEASE_PUBKEY`], a trust root distinct from the plugin-publisher
//! store, and lands BEFORE any field is trusted: a manifest that does
//! not verify is refused wholesale — the caller never sees its claimed
//! version or checksums.
//!
//! The fetches are seams ([`UpdateFetch`] for the manifest,
//! [`ArtifactFetch`] for the artifact): prod reads the repo's latest
//! GitHub release over HTTPS, tests inject fixture bodies, so the trust
//! path is exercised with no live network.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, VerifyingKey};
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde::Deserialize;
use serde_json::{Value, json};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn invalid(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::InvalidInput(msg.into())
}

/// The release signing pubkey (base64 32-byte ed25519), mirrored at
/// `docs/release-pubkey.txt`. The private half lives only in the
/// `REMOTEASE_RELEASE_KEY` GitHub secret — never in this repo.
pub const RELEASE_PUBKEY: &str = "p/O73Rnh9pHFJWpG+W67C2LuK2aWKVd30nlzcxrGdMU=";

/// Where prod fetches the manifest: `update.json` attached to the
/// repo's latest GitHub release.
pub const UPDATE_URL: &str =
    "https://github.com/ShubhanshuGautamSG/RemotEase-oss/releases/latest/download/update.json";

/// Total budget for the manifest fetch — a stalled response errors the
/// call, it never parks.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Domain separator for release-manifest signatures — same scheme as
/// plugin signatures (`remotease-plugin-v1`), distinct domain so a
/// signature can never be transplanted across protocols.
const SIG_DOMAIN: &[u8] = b"remotease-release-v1\0";

/// The bytes a release signature covers: domain prefix + canonical
/// manifest text, so a signature binds to exactly this version, tag,
/// and set of sums under this scheme version.
fn sig_message(text: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(SIG_DOMAIN.len() + text.len());
    message.extend_from_slice(SIG_DOMAIN);
    message.extend_from_slice(text);
    message
}

/// Canonical signed text: `"{version}\n{tag}\n"` followed by the
/// canonical `SHA256SUMS` lines. `version`/`tag` sit inside the signed
/// payload — a forged manifest that only edits them fails
/// verification, so update checks can never be steered by a tampered
/// version or pointed at an attacker-chosen tag.
pub fn manifest_text(version: &str, tag: &str, sums: &BTreeMap<String, String>) -> String {
    format!("{version}\n{tag}\n{}", sha256sums_text(sums))
}

/// Canonical `SHA256SUMS` text: one `<sha256>  <name>` line per
/// artifact, the lines sorted byte-wise, each newline-terminated. This
/// is exactly what `scripts/release-manifest.sh` writes (`LC_ALL=C
/// sort`) and the tail of [`manifest_text`] — the manifest JSON's
/// `sha256sums` object is rebuilt into this form for verification.
pub fn sha256sums_text(sums: &BTreeMap<String, String>) -> String {
    let mut lines: Vec<String> = sums
        .iter()
        .map(|(name, sha)| format!("{sha}  {name}"))
        .collect();
    lines.sort();
    let mut text = String::new();
    for line in lines {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

/// The fetched manifest. Fields are parsed to find the signature, but
/// NOTHING in them is trusted until [`verify_manifest`] passes.
#[derive(Debug, Deserialize)]
struct UpdateManifest {
    version: String,
    tag: String,
    sha256sums: BTreeMap<String, String>,
    signature: String,
}

/// Parse `body` and verify `signature` over the canonical sums text
/// under `pubkey`. Fail closed: unparseable JSON, a missing/malformed
/// signature, or a signature that does not verify are all
/// `InvalidInput` — the manifest's claims are never reported.
fn verify_manifest(body: &str, pubkey: &VerifyingKey) -> Result<UpdateManifest, CapabilityError> {
    let manifest: UpdateManifest = serde_json::from_str(body)
        .map_err(|_| invalid("release manifest is not the expected JSON shape"))?;
    let sig = B64
        .decode(manifest.signature.trim())
        .ok()
        .and_then(|bytes| Signature::from_slice(&bytes).ok())
        .ok_or_else(|| invalid("release manifest signature is not base64 ed25519"))?;
    let text = manifest_text(&manifest.version, &manifest.tag, &manifest.sha256sums);
    pubkey
        .verify_strict(&sig_message(text.as_bytes()), &sig)
        .map_err(|_| invalid("release manifest signature does not verify"))?;
    Ok(manifest)
}

/// Is `a` strictly newer than `b` under semver rules — prereleases
/// order before their release (`0.2.0-rc.1` < `0.2.0`), and an
/// optional `v` prefix is tolerated on either side. `None` when either
/// side is not a semver version this check can reason about.
fn version_gt(a: &str, b: &str) -> Option<bool> {
    fn strip(v: &str) -> &str {
        v.strip_prefix('v').unwrap_or(v)
    }
    let av = semver::Version::parse(strip(a)).ok()?;
    let bv = semver::Version::parse(strip(b)).ok()?;
    Some(av > bv)
}

/// The rustc-style triple release artifact names embed
/// (`remotease-<version>-<triple>.tar.gz` / `.zip`), or `None` on a
/// platform the release matrix does not ship — `artifact_for_os` is
/// `null` there rather than guessing. Every triple mapped here is
/// built by the release matrix in `docs/release.yml` (ubuntu-latest,
/// ubuntu-24.04-arm, windows-latest, windows-11-arm, macos-latest,
/// macos-13); a mapping that outruns the matrix would offer updates
/// that can never be fetched.
pub fn host_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => Some("aarch64-pc-windows-msvc"),
        _ => None,
    }
}

/// The manifest-fetch seam. `update.check` and `remotease update`
/// ([`SelfUpdate`]) take one so tests inject fixture bodies — no live
/// network in the trust path.
#[async_trait]
pub trait UpdateFetch: Send + Sync {
    /// The `update.json` body, or a typed error — callers never see a
    /// partial or unchecked response.
    async fn fetch(&self) -> Result<String, CapabilityError>;
}

/// Prod fetch: GET [`UPDATE_URL`] over HTTPS, ~30s total budget.
pub struct GithubUpdateFetch {
    url: String,
}

impl GithubUpdateFetch {
    pub fn new() -> Self {
        Self {
            url: UPDATE_URL.to_string(),
        }
    }

    /// Point at a manifest mirror/staging URL. Tests use their own
    /// [`UpdateFetch`] impls; this exists for non-default deploys.
    pub fn with_url(url: impl Into<String>) -> Self {
        Self { url: url.into() }
    }
}

impl Default for GithubUpdateFetch {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl UpdateFetch for GithubUpdateFetch {
    async fn fetch(&self) -> Result<String, CapabilityError> {
        let client = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .build()
            .map_err(|e| internal(format!("update manifest client: {e}")))?;
        let resp = client
            .get(&self.url)
            .send()
            .await
            .map_err(|e| internal(format!("update manifest fetch failed: {e}")))?
            .error_for_status()
            .map_err(|e| internal(format!("update manifest fetch failed: {e}")))?;
        resp.text()
            .await
            .map_err(|e| internal(format!("update manifest read failed: {e}")))
    }
}

/// The committed release trust root as a verifying key — `plugin_registry`
/// verifies the signed plugin index against the same key.
pub(crate) fn release_pubkey() -> VerifyingKey {
    // The committed trust root is fixed at build time — an invalid
    // literal is a build defect, not a runtime condition (covered by a
    // test asserting it decodes).
    let bytes = B64
        .decode(RELEASE_PUBKEY.trim())
        .expect("RELEASE_PUBKEY is base64");
    let bytes: [u8; 32] = bytes.try_into().expect("RELEASE_PUBKEY is 32 bytes");
    VerifyingKey::from_bytes(&bytes).expect("RELEASE_PUBKEY is a valid ed25519 key")
}

/// `update.check{}` → `{current_version, latest_version,
/// update_available, artifact_for_os}` — fetches the signed release
/// manifest and reports it only after the signature verifies. Not
/// `human_only` (agents may check), not `long_running` (one bounded
/// fetch). Reports nothing destructive — just whether a newer signed
/// release exists.
pub struct UpdateCheckCapability {
    fetch: Arc<dyn UpdateFetch>,
    pubkey: VerifyingKey,
}

impl UpdateCheckCapability {
    /// Production wiring: the GitHub latest-release fetch + the
    /// committed [`RELEASE_PUBKEY`].
    pub fn github() -> Self {
        Self::with_fetch(Arc::new(GithubUpdateFetch::new()), release_pubkey())
    }

    /// Custom fetch + trust root — the test seam (fixture manifests
    /// signed by fixture keys) and non-default release sources.
    pub fn with_fetch(fetch: Arc<dyn UpdateFetch>, pubkey: VerifyingKey) -> Self {
        Self { fetch, pubkey }
    }
}

#[async_trait]
impl Capability for UpdateCheckCapability {
    fn name(&self) -> &str {
        "update.check"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "current_version": { "type": "string" },
                    "latest_version": { "type": "string" },
                    "update_available": { "type": "boolean" },
                    "artifact_for_os": {
                        "type": ["object", "null"],
                        "properties": {
                            "name": { "type": "string" },
                            "sha256": { "type": "string" }
                        }
                    }
                }
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let body = self.fetch.fetch().await?;
        // Signature gate: nothing in the manifest is trusted until this
        // returns Ok — a forged manifest errors here, unsigned.
        let manifest = verify_manifest(&body, &self.pubkey)?;
        let current = env!("CARGO_PKG_VERSION");
        let update_available = version_gt(&manifest.version, current)
            .ok_or_else(|| invalid("release manifest version is not semver"))?;
        let artifact = host_target().and_then(|triple| {
            manifest
                .sha256sums
                .iter()
                .find(|(name, _)| name.contains(triple))
                .map(|(name, sha)| json!({ "name": name, "sha256": sha }))
        });
        Ok(json!({
            "current_version": current,
            "latest_version": manifest.version,
            "update_available": update_available,
            "artifact_for_os": artifact,
        }))
    }
}

// ------------------------------------------------------------------
// `remotease update` — unix self-replace
//
// The running binary swaps itself out: download the verified
// manifest's artifact for this triple, hash-check it against the
// signed sums, extract its `remotease` member next to the exe, then
// rename exe → exe.bak and .new → exe. Every check lands before any
// mutation: a forged manifest, a sha mismatch, or a bundle without an
// executable `remotease` member leaves the install untouched.
// ------------------------------------------------------------------

/// Total budget for the artifact download — same bound `cli.bootstrap`
/// gives the node dist; a stalled download errors, it never parks.
const ARTIFACT_TIMEOUT: Duration = Duration::from_secs(600);

/// The artifact-download seam — prod streams the release asset named by
/// the verified manifest, tests inject fixture bytes. `dest` is a temp
/// file next to the exe so the final rename never crosses filesystems.
#[async_trait]
pub trait ArtifactFetch: Send + Sync {
    /// Fetch artifact `name` from release `tag` into `dest`, or a typed
    /// error — callers never see a partial or unchecked download.
    async fn fetch(&self, tag: &str, name: &str, dest: &Path) -> Result<(), CapabilityError>;
}

/// Prod fetch: `releases/download/<tag>/<name>` on this repo — `tag`
/// comes from the signature-verified manifest, the base URL is fixed
/// here, and `name` is confined to a single path segment so a manifest
/// name can never redirect the download off the release.
pub struct GithubArtifactFetch {
    base: String,
}

impl GithubArtifactFetch {
    pub fn new() -> Self {
        Self {
            base: "https://github.com/ShubhanshuGautamSG/RemotEase-oss/releases/download"
                .to_string(),
        }
    }

    /// Point at a mirror/staging host. Tests use their own
    /// [`ArtifactFetch`] impls; this exists for non-default deploys.
    pub fn with_base(base: impl Into<String>) -> Self {
        Self { base: base.into() }
    }
}

impl Default for GithubArtifactFetch {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ArtifactFetch for GithubArtifactFetch {
    async fn fetch(&self, tag: &str, name: &str, dest: &Path) -> Result<(), CapabilityError> {
        if name.contains('/') || name.contains("..") {
            return Err(invalid(format!(
                "release artifact name {name:?} is not a bare filename"
            )));
        }
        let url = format!("{}/{tag}/{name}", self.base);
        let client = reqwest::Client::builder()
            .timeout(ARTIFACT_TIMEOUT)
            .build()
            .map_err(|e| internal(format!("update artifact client: {e}")))?;
        let mut resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| internal(format!("update artifact download failed: {e}")))?
            .error_for_status()
            .map_err(|e| internal(format!("update artifact download failed: {e}")))?;
        // Stream to disk — the artifact is tens of MB and must never
        // be buffered whole in memory.
        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|e| internal(format!("write update artifact: {e}")))?;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| internal(format!("update artifact download failed: {e}")))?
        {
            use tokio::io::AsyncWriteExt as _;
            file.write_all(&chunk)
                .await
                .map_err(|e| internal(format!("write update artifact: {e}")))?;
        }
        use tokio::io::AsyncWriteExt as _;
        file.flush()
            .await
            .map_err(|e| internal(format!("write update artifact: {e}")))?;
        Ok(())
    }
}

/// What a [`SelfUpdate::run`] did — the CLI renders one line per case.
#[derive(Debug)]
pub enum SelfUpdateOutcome {
    /// The running version already matches (or exceeds) the latest
    /// signed release — nothing downloaded, nothing moved.
    UpToDate { current: String, latest: String },
    /// `--dry-run`: a newer verified release exists but nothing was
    /// downloaded or replaced.
    Available {
        current: String,
        latest: String,
        artifact: String,
    },
    /// `exe` was replaced; the previous binary is kept at `backup`.
    Updated {
        from: String,
        to: String,
        artifact: String,
        backup: PathBuf,
    },
}

/// The self-update driver. Fetches and verifies the signed release
/// manifest through the same trust path as `update.check`, then — on
/// unix — replaces the running binary with the verified artifact's
/// `remotease` member, keeping `<exe>.bak`.
pub struct SelfUpdate {
    fetch: Arc<dyn UpdateFetch>,
    artifacts: Arc<dyn ArtifactFetch>,
    pubkey: VerifyingKey,
}

impl SelfUpdate {
    /// Production wiring: GitHub latest-release manifest + artifact
    /// downloads, verified against the committed [`RELEASE_PUBKEY`].
    pub fn github() -> Self {
        Self::with_fetch(
            Arc::new(GithubUpdateFetch::new()),
            Arc::new(GithubArtifactFetch::new()),
            release_pubkey(),
        )
    }

    /// Custom fetches + trust root — the test seam (fixture manifests
    /// and artifacts signed by fixture keys, no live network).
    pub fn with_fetch(
        fetch: Arc<dyn UpdateFetch>,
        artifacts: Arc<dyn ArtifactFetch>,
        pubkey: VerifyingKey,
    ) -> Self {
        Self {
            fetch,
            artifacts,
            pubkey,
        }
    }

    /// The prod download-verify-swap core pointed at arbitrary URLs:
    /// `manifest_url` is the full `update.json` URL and `artifact_base`
    /// the `releases/download`-style prefix the verified tag + artifact
    /// name hang off. Same fetch → verify → swap path as
    /// [`SelfUpdate::github`] — [`SelfUpdate::run`] takes the target
    /// exe path, so e2e tests run this against a loopback fixture
    /// release server and a temp-dir binary copy, and mirror deploys
    /// point it at their own release host.
    pub fn with_urls(
        manifest_url: impl Into<String>,
        artifact_base: impl Into<String>,
        pubkey: VerifyingKey,
    ) -> Self {
        Self::with_fetch(
            Arc::new(GithubUpdateFetch::with_url(manifest_url)),
            Arc::new(GithubArtifactFetch::with_base(artifact_base)),
            pubkey,
        )
    }

    /// Check for and (unless `dry_run`) apply an update to `exe` —
    /// `std::env::current_exe()` in prod, a temp-dir fake in tests.
    ///
    /// Fail closed at every step: unverifiable manifest → refused
    /// before any field is read; no artifact for this triple → typed
    /// error; sha mismatch or a bundle without an executable
    /// `remotease` member → abort with the exe untouched.
    pub async fn run(
        &self,
        exe: &Path,
        dry_run: bool,
    ) -> Result<SelfUpdateOutcome, CapabilityError> {
        let body = self.fetch.fetch().await?;
        // Signature gate: nothing in the manifest is trusted until this
        // returns Ok — the same gate `update.check` enforces.
        let manifest = verify_manifest(&body, &self.pubkey)?;
        let current = env!("CARGO_PKG_VERSION").to_string();
        let update_available = version_gt(&manifest.version, &current)
            .ok_or_else(|| invalid("release manifest version is not semver"))?;
        if !update_available {
            return Ok(SelfUpdateOutcome::UpToDate {
                current,
                latest: manifest.version,
            });
        }
        let triple =
            host_target().ok_or_else(|| invalid("this platform has no release artifact"))?;
        let (name, want_sha) = manifest
            .sha256sums
            .iter()
            .find(|(n, _)| n.contains(triple))
            .map(|(n, s)| (n.clone(), s.clone()))
            .ok_or_else(|| {
                invalid(format!(
                    "release {} ships no artifact for {triple}",
                    manifest.version
                ))
            })?;
        if dry_run {
            return Ok(SelfUpdateOutcome::Available {
                current,
                latest: manifest.version,
                artifact: name,
            });
        }

        // Download to a uniquely-named temp file next to the exe — same
        // filesystem, so the final rename is atomic. The guard deletes
        // it on drop; a failed verify/extract leaves nothing behind.
        let dir = exe
            .parent()
            .ok_or_else(|| internal("cannot locate the executable's directory"))?;
        let part_guard = tempfile::Builder::new()
            .prefix(".remotease-update-")
            .suffix(".part")
            .tempfile_in(dir)
            .map_err(|e| internal(format!("create download temp file: {e}")))?;
        self.artifacts
            .fetch(&manifest.tag, &name, part_guard.path())
            .await?;

        // Hash + extract + rename are blocking fs — keep them off the
        // runtime threads.
        let part = part_guard.path().to_path_buf();
        let exe_path = exe.to_path_buf();
        let backup = tokio::task::spawn_blocking(move || apply_update(&part, &want_sha, &exe_path))
            .await
            .map_err(|e| internal(format!("update task panicked: {e}")))??;
        Ok(SelfUpdateOutcome::Updated {
            from: current,
            to: manifest.version,
            artifact: name,
            backup,
        })
    }
}

/// Hex sha256 of a file — the downloaded artifact is compared against
/// the signature-verified manifest entry before it is ever unpacked.
fn sha256_file(path: &Path) -> Result<String, CapabilityError> {
    use sha2::{Digest, Sha256};
    let mut file = fs::File::open(path).map_err(|e| internal(format!("read artifact: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)
            .map_err(|e| internal(format!("hash artifact: {e}")))?;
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

/// `path` + appended suffix (`remotease` → `remotease.bak`) — never
/// `with_extension`, which would replace rather than append.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Verify `archive`'s sha256 against the manifest, extract its
/// executable `remotease` member to `<exe>.new`, then rename exe →
/// `<exe>.bak` and `.new` → exe. Returns the backup path. Blocking fs —
/// callers run it under `spawn_blocking`.
fn apply_update(archive: &Path, want_sha: &str, exe: &Path) -> Result<PathBuf, CapabilityError> {
    let digest = sha256_file(archive)?;
    if !digest.eq_ignore_ascii_case(want_sha) {
        return Err(internal(format!(
            "update artifact sha256 mismatch (manifest wants {want_sha})"
        )));
    }
    let new_path = with_suffix(exe, ".new");
    let result = (|| {
        extract_remotease_member(archive, &new_path)?;
        // exe → .bak first: if the install rename fails the previous
        // binary is restored, so a failed update never leaves the
        // install without an exe.
        let bak = with_suffix(exe, ".bak");
        fs::rename(exe, &bak).map_err(|e| internal(format!("back up {}: {e}", exe.display())))?;
        if let Err(e) = fs::rename(&new_path, exe) {
            let _ = fs::rename(&bak, exe);
            return Err(internal(format!("install {}: {e}", exe.display())));
        }
        Ok(bak)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&new_path);
    }
    result
}

/// Extract the `remotease` member of a release tar.gz to `dest`.
///
/// The member must be a regular file carrying an exec bit in the
/// archive (release `package.sh` stages it at 0755) — a bundle whose
/// binary is missing or non-executable is not a usable update and is
/// refused before `dest` is written.
fn extract_remotease_member(archive: &Path, dest: &Path) -> Result<(), CapabilityError> {
    let file = fs::File::open(archive).map_err(|e| internal(format!("read artifact: {e}")))?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);
    let entries = archive
        .entries()
        .map_err(|e| internal(format!("read artifact archive: {e}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| internal(format!("read artifact entry: {e}")))?;
        let is_remotease = entry
            .path()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_os_string()))
            .is_some_and(|n| n == "remotease");
        if !is_remotease {
            continue;
        }
        if entry.header().entry_type() != tar::EntryType::Regular {
            return Err(internal("artifact remotease member is not a regular file"));
        }
        if entry.header().mode().unwrap_or(0) & 0o111 == 0 {
            return Err(internal("artifact remotease member is not executable"));
        }
        let mut out =
            fs::File::create(dest).map_err(|e| internal(format!("write new binary: {e}")))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|e| internal(format!("extract remotease: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dest, fs::Permissions::from_mode(0o755))
                .map_err(|e| internal(format!("chmod new binary: {e}")))?;
        }
        return Ok(());
    }
    Err(internal("release artifact has no remotease member"))
}

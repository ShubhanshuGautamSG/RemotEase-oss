//! `remotease update` — unix self-replace driven by the signed release
//! manifest. Unit cases inject the manifest + artifact seams; the e2e
//! section drives the prod reqwest fetchers against a loopback fixture
//! release server (no egress either way). Signature verification runs
//! against a fixture keypair, never the shipped `RELEASE_PUBKEY`.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signer, SigningKey};
use remotease_platform_caps::update::{
    ArtifactFetch, SelfUpdate, SelfUpdateOutcome, UpdateFetch, host_target, manifest_text,
};
use remotease_registry::CapabilityError;
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

const SEED: [u8; 32] = [7u8; 32];
const NEW_VERSION: &str = "9.9.9";

fn fixture_key() -> SigningKey {
    SigningKey::from_bytes(&SEED)
}

/// The `update.json` body for `sums`, signed by `key` — same scheme the
/// release script emits.
fn manifest_json(
    version: &str,
    tag: &str,
    sums: &BTreeMap<String, String>,
    key: &SigningKey,
) -> String {
    let mut message = b"remotease-release-v1\0".to_vec();
    message.extend_from_slice(manifest_text(version, tag, sums).as_bytes());
    let sig = key.sign(&message);
    json!({
        "version": version,
        "tag": tag,
        "sha256sums": sums,
        "signature": B64.encode(sig.to_bytes()),
    })
    .to_string()
}

/// A tar.gz bundle in the shape `scripts/package.sh` ships:
/// `remotease-<ver>-<triple>/remotease` carrying `binary` at mode 0755.
fn bundle_tar_gz(binary: &[u8], member_mode: u32) -> Vec<u8> {
    let member = format!("remotease-{NEW_VERSION}-x86_64-unknown-linux-gnu/remotease");
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(member_mode);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder.append_data(&mut header, member, binary).unwrap();
        builder.finish().unwrap();
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&tar_bytes).unwrap();
    encoder.finish().unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `sha256sums` naming the bundle artifact for the host triple so the
/// update path resolves exactly one candidate.
fn sums_for(artifact: &[u8]) -> BTreeMap<String, String> {
    let mut sums = BTreeMap::new();
    let triple = host_target().expect("test host must be a release target");
    sums.insert(
        format!("remotease-{NEW_VERSION}-{triple}.tar.gz"),
        sha256_hex(artifact),
    );
    sums
}

struct FixtureManifest(Result<String, CapabilityError>);

#[async_trait::async_trait]
impl UpdateFetch for FixtureManifest {
    async fn fetch(&self) -> Result<String, CapabilityError> {
        match &self.0 {
            Ok(body) => Ok(body.clone()),
            Err(_) => Err(CapabilityError::Internal("offline".to_string())),
        }
    }
}

/// Artifact seam returning canned bytes; `calls` proves whether the
/// download ever ran (it must not for dry-run / up-to-date).
struct FixtureArtifact {
    bytes: Vec<u8>,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl ArtifactFetch for FixtureArtifact {
    async fn fetch(&self, _tag: &str, _name: &str, dest: &Path) -> Result<(), CapabilityError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::fs::write(dest, &self.bytes)
            .map_err(|e| CapabilityError::Internal(format!("fixture write: {e}")))
    }
}

fn updater(manifest: String, artifact: Vec<u8>, calls: Arc<AtomicUsize>) -> SelfUpdate {
    let key = fixture_key();
    SelfUpdate::with_fetch(
        Arc::new(FixtureManifest(Ok(manifest))),
        Arc::new(FixtureArtifact {
            bytes: artifact,
            calls,
        }),
        key.verifying_key(),
    )
}

/// A fake installed binary in a temp dir — `run` replaces it in place.
fn fake_exe(dir: &Path) -> std::path::PathBuf {
    let exe = dir.join("remotease");
    std::fs::write(&exe, b"OLD BINARY").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    exe
}

#[tokio::test]
async fn good_artifact_replaces_exe_and_keeps_bak() {
    let dir = tempdir().unwrap();
    let exe = fake_exe(dir.path());
    let bundle = bundle_tar_gz(b"NEW BINARY", 0o755);
    let calls = Arc::new(AtomicUsize::new(0));
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums_for(&bundle), &fixture_key());

    let outcome = updater(manifest, bundle, calls)
        .run(&exe, false)
        .await
        .unwrap();
    match outcome {
        SelfUpdateOutcome::Updated { to, .. } => assert_eq!(to, NEW_VERSION),
        other => panic!("expected Updated, got {other:?}"),
    }
    assert_eq!(std::fs::read(&exe).unwrap(), b"NEW BINARY");
    assert_eq!(
        std::fs::read(dir.path().join("remotease.bak")).unwrap(),
        b"OLD BINARY"
    );
    assert!(
        !dir.path().join("remotease.new").exists(),
        ".new must be consumed by the rename"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "replaced exe must stay executable");
    }
}

#[tokio::test]
async fn sha_mismatch_aborts_without_touching_exe() {
    let dir = tempdir().unwrap();
    let exe = fake_exe(dir.path());
    let bundle = bundle_tar_gz(b"NEW BINARY", 0o755);
    // Manifest claims a different sha than the downloaded bytes —
    // verification must abort BEFORE anything on disk moves.
    let mut sums = BTreeMap::new();
    let triple = host_target().unwrap();
    sums.insert(
        format!("remotease-{NEW_VERSION}-{triple}.tar.gz"),
        "f".repeat(64),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums, &fixture_key());

    let err = updater(manifest, bundle, calls)
        .run(&exe, false)
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::Internal(_)), "{err:?}");
    assert_eq!(std::fs::read(&exe).unwrap(), b"OLD BINARY");
    assert!(!dir.path().join("remotease.bak").exists());
    assert!(!dir.path().join("remotease.new").exists());
}

#[tokio::test]
async fn up_to_date_is_a_noop() {
    let dir = tempdir().unwrap();
    let exe = fake_exe(dir.path());
    let bundle = bundle_tar_gz(b"NEW BINARY", 0o755);
    let calls = Arc::new(AtomicUsize::new(0));
    let manifest = manifest_json(
        env!("CARGO_PKG_VERSION"),
        "current",
        &sums_for(&bundle),
        &fixture_key(),
    );
    let calls_read = calls.clone();
    let outcome = updater(manifest, bundle, calls)
        .run(&exe, false)
        .await
        .unwrap();
    assert!(
        matches!(outcome, SelfUpdateOutcome::UpToDate { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        calls_read.load(Ordering::SeqCst),
        0,
        "no download when up to date"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), b"OLD BINARY");
}

#[tokio::test]
async fn dry_run_reports_without_downloading() {
    let dir = tempdir().unwrap();
    let exe = fake_exe(dir.path());
    let bundle = bundle_tar_gz(b"NEW BINARY", 0o755);
    let calls = Arc::new(AtomicUsize::new(0));
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums_for(&bundle), &fixture_key());
    let calls_read = calls.clone();
    let outcome = updater(manifest, bundle, calls)
        .run(&exe, true)
        .await
        .unwrap();
    match outcome {
        SelfUpdateOutcome::Available { artifact, .. } => {
            assert!(artifact.contains(host_target().unwrap()), "{artifact}");
        }
        other => panic!("expected Available, got {other:?}"),
    }
    assert_eq!(
        calls_read.load(Ordering::SeqCst),
        0,
        "dry-run must not download"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), b"OLD BINARY");
}

#[tokio::test]
async fn bad_signature_aborts_before_download() {
    let dir = tempdir().unwrap();
    let exe = fake_exe(dir.path());
    let bundle = bundle_tar_gz(b"NEW BINARY", 0o755);
    // Signed by an untrusted key — nothing in the manifest may be trusted.
    let other = SigningKey::from_bytes(&[9u8; 32]);
    let calls = Arc::new(AtomicUsize::new(0));
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums_for(&bundle), &other);
    let calls_read = calls.clone();
    let err = updater(manifest, bundle, calls)
        .run(&exe, false)
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)), "{err:?}");
    assert_eq!(calls_read.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&exe).unwrap(), b"OLD BINARY");
}

#[tokio::test]
async fn non_executable_member_is_refused() {
    let dir = tempdir().unwrap();
    let exe = fake_exe(dir.path());
    // A bundle whose `remotease` member lost its exec bit is not a
    // usable update — refuse it rather than installing a dead binary.
    let bundle = bundle_tar_gz(b"NEW BINARY", 0o644);
    let calls = Arc::new(AtomicUsize::new(0));
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums_for(&bundle), &fixture_key());
    let err = updater(manifest, bundle, calls)
        .run(&exe, false)
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::Internal(_)), "{err:?}");
    assert_eq!(std::fs::read(&exe).unwrap(), b"OLD BINARY");
    assert!(!dir.path().join("remotease.bak").exists());
}

#[tokio::test]
async fn archive_without_remotease_member_is_refused() {
    let dir = tempdir().unwrap();
    let exe = fake_exe(dir.path());
    // A tar.gz with a different payload — nothing named `remotease`.
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_mode(0o755);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder
            .append_data(&mut header, "bundle/README", &b"abc"[..])
            .unwrap();
        builder.finish().unwrap();
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&tar_bytes).unwrap();
    let bundle = encoder.finish().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums_for(&bundle), &fixture_key());
    let err = updater(manifest, bundle, calls)
        .run(&exe, false)
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::Internal(_)), "{err:?}");
    assert_eq!(std::fs::read(&exe).unwrap(), b"OLD BINARY");
}

// ------------------------------------------------------------------
// e2e over a real loopback HTTP fixture — the prod reqwest fetchers
// (`GithubUpdateFetch`/`GithubArtifactFetch` via `SelfUpdate::with_urls`)
// drive fetch → manifest verify → streamed download → sha256 → extract
// → rename against a COPY of a binary in a temp dir. Never the live
// test binary, never the repo's artifacts.
// ------------------------------------------------------------------

/// A loopback HTTP/1.1 fixture release server: `routes` maps request
/// path → response body, unknown paths 404. Every requested path is
/// recorded in `hits` so a test can prove the artifact download did or
/// did not run. Returns the server's base URL.
fn release_server(routes: HashMap<String, Vec<u8>>, hits: Arc<Mutex<Vec<String>>>) -> String {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = std_listener.local_addr().unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let routes = routes.clone();
            let hits = hits.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let path = req
                    .split(|&b| b == b' ')
                    .nth(1)
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .unwrap_or_default();
                hits.lock().unwrap().push(path.clone());
                let (status, body) = match routes.get(&path) {
                    Some(b) => ("200 OK", b.clone()),
                    None => ("404 Not Found", Vec::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    format!("http://{addr}")
}

/// A copy of a real binary in `dir` — the self-replace runs against
/// this, never against the live test exe it was copied from.
fn installed_copy(dir: &Path) -> std::path::PathBuf {
    let exe = dir.join("remotease");
    std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    exe
}

/// A signed fixture release on a loopback server: `update.json` at the
/// root plus the `remotease` bundle for the host triple under
/// `/<tag>/<name>` — the layout `GithubArtifactFetch` downloads.
/// Returns `(artifact_base_url, manifest_url, hits)`.
fn serve_fixture_release(
    version: &str,
    tag: &str,
    bundle: &[u8],
    manifest: String,
) -> (String, String, Arc<Mutex<Vec<String>>>) {
    let triple = host_target().unwrap();
    let hits = Arc::new(Mutex::new(Vec::new()));
    let base = release_server(
        HashMap::from([
            ("/update.json".to_string(), manifest.into_bytes()),
            (
                format!("/{tag}/remotease-{version}-{triple}.tar.gz"),
                bundle.to_vec(),
            ),
        ]),
        hits.clone(),
    );
    (base.clone(), format!("{base}/update.json"), hits)
}

#[tokio::test]
async fn e2e_update_replaces_binary_copy_over_http() {
    let dir = tempdir().unwrap();
    let exe = installed_copy(dir.path());
    let old_bytes = std::fs::read(&exe).unwrap();
    let bundle = bundle_tar_gz(b"NEW BINARY", 0o755);
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums_for(&bundle), &fixture_key());
    let (base, manifest_url, hits) =
        serve_fixture_release(NEW_VERSION, "v9.9.9", &bundle, manifest);

    let outcome = SelfUpdate::with_urls(manifest_url, base, fixture_key().verifying_key())
        .run(&exe, false)
        .await
        .unwrap();
    match outcome {
        SelfUpdateOutcome::Updated { to, backup, .. } => {
            assert_eq!(to, NEW_VERSION);
            assert_eq!(backup, dir.path().join("remotease.bak"));
        }
        other => panic!("expected Updated, got {other:?}"),
    }
    assert_eq!(std::fs::read(&exe).unwrap(), b"NEW BINARY");
    assert_eq!(
        std::fs::read(dir.path().join("remotease.bak")).unwrap(),
        old_bytes,
        ".bak must hold the previous binary byte-for-byte"
    );
    assert!(
        !dir.path().join("remotease.new").exists(),
        ".new must be consumed by the rename"
    );
    let triple = host_target().unwrap();
    let got = hits.lock().unwrap().clone();
    assert_eq!(
        got,
        vec![
            "/update.json".to_string(),
            format!("/v9.9.9/remotease-{NEW_VERSION}-{triple}.tar.gz"),
        ],
        "the real download must hit the signed manifest then the artifact"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "replaced exe must stay executable");
    }
}

#[tokio::test]
async fn e2e_dry_run_reports_without_touching_binary() {
    let dir = tempdir().unwrap();
    let exe = installed_copy(dir.path());
    let old_bytes = std::fs::read(&exe).unwrap();
    let bundle = bundle_tar_gz(b"NEW BINARY", 0o755);
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums_for(&bundle), &fixture_key());
    let (base, manifest_url, hits) =
        serve_fixture_release(NEW_VERSION, "v9.9.9", &bundle, manifest);

    let outcome = SelfUpdate::with_urls(manifest_url, base, fixture_key().verifying_key())
        .run(&exe, true)
        .await
        .unwrap();
    match outcome {
        SelfUpdateOutcome::Available {
            latest, artifact, ..
        } => {
            assert_eq!(latest, NEW_VERSION);
            assert!(artifact.contains(host_target().unwrap()), "{artifact}");
        }
        other => panic!("expected Available, got {other:?}"),
    }
    assert_eq!(std::fs::read(&exe).unwrap(), old_bytes);
    assert!(!dir.path().join("remotease.bak").exists());
    assert!(!dir.path().join("remotease.new").exists());
    assert_eq!(
        hits.lock().unwrap().as_slice(),
        &["/update.json".to_string()],
        "dry-run fetches the manifest only — never the artifact"
    );
}

#[tokio::test]
async fn e2e_tampered_artifact_leaves_binary_untouched() {
    let dir = tempdir().unwrap();
    let exe = installed_copy(dir.path());
    let old_bytes = std::fs::read(&exe).unwrap();
    // The signed manifest checksums the GOOD bundle, but the server
    // ships tampered bytes — the streamed download's sha256 fails and
    // nothing on disk may move.
    let good = bundle_tar_gz(b"NEW BINARY", 0o755);
    let tampered = bundle_tar_gz(b"TAMPERED BINARY", 0o755);
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums_for(&good), &fixture_key());
    let (base, manifest_url, _hits) =
        serve_fixture_release(NEW_VERSION, "v9.9.9", &tampered, manifest);

    let err = SelfUpdate::with_urls(manifest_url, base, fixture_key().verifying_key())
        .run(&exe, false)
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::Internal(_)), "{err:?}");
    assert_eq!(
        std::fs::read(&exe).unwrap(),
        old_bytes,
        "a sha-mismatched artifact must leave the binary byte-identical"
    );
    assert!(!dir.path().join("remotease.bak").exists());
    assert!(!dir.path().join("remotease.new").exists());
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".part"))
        .collect();
    assert!(leftovers.is_empty(), "leftover part files: {leftovers:?}");
}

#[tokio::test]
async fn e2e_wrong_key_manifest_is_refused_before_download() {
    let dir = tempdir().unwrap();
    let exe = installed_copy(dir.path());
    let old_bytes = std::fs::read(&exe).unwrap();
    let bundle = bundle_tar_gz(b"NEW BINARY", 0o755);
    // Signed by a key the updater does not trust — the manifest's
    // claims are never read, so the artifact request must never fire.
    let other = SigningKey::from_bytes(&[9u8; 32]);
    let manifest = manifest_json(NEW_VERSION, "v9.9.9", &sums_for(&bundle), &other);
    let (base, manifest_url, hits) =
        serve_fixture_release(NEW_VERSION, "v9.9.9", &bundle, manifest);

    let err = SelfUpdate::with_urls(manifest_url, base, fixture_key().verifying_key())
        .run(&exe, false)
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)), "{err:?}");
    assert_eq!(std::fs::read(&exe).unwrap(), old_bytes);
    assert!(!dir.path().join("remotease.bak").exists());
    assert!(
        !hits.lock().unwrap().iter().any(|p| p.ends_with(".tar.gz")),
        "an unverifiable manifest must abort before the artifact download"
    );
}

#[tokio::test]
async fn offline_manifest_fetch_is_a_typed_error() {
    let dir = tempdir().unwrap();
    let exe = fake_exe(dir.path());
    let calls = Arc::new(AtomicUsize::new(0));
    let key = fixture_key();
    let updater = SelfUpdate::with_fetch(
        Arc::new(FixtureManifest(Err(CapabilityError::Internal(
            "offline".into(),
        )))),
        Arc::new(FixtureArtifact {
            bytes: Vec::new(),
            calls: calls.clone(),
        }),
        key.verifying_key(),
    );
    let err = updater.run(&exe, false).await.unwrap_err();
    assert!(matches!(err, CapabilityError::Internal(_)), "{err:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&exe).unwrap(), b"OLD BINARY");
}

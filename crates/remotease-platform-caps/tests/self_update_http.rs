//! `remotease update` over a real HTTP release (M14 T2): a fixture
//! release — sentinel-binary tarball + signed `update.json` — served by
//! a loopback axum app; the PRODUCTION fetch impls
//! ([`GithubUpdateFetch`] / [`GithubArtifactFetch`], pointed at the
//! fixture server) drive the real download → verify → swap. The target
//! exe is a fake file in a temp dir — never the running test binary.
//!
//! Covered: new bytes land with `<exe>.bak` holding the old binary;
//! dry-run reports without downloading; a sha-mismatch artifact leaves
//! the exe untouched; a manifest signed by the wrong key is refused
//! before any artifact fetch.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::Path as AxPath;
use axum::response::IntoResponse;
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signer, SigningKey};
use remotease_platform_caps::update::{
    GithubArtifactFetch, GithubUpdateFetch, SelfUpdate, SelfUpdateOutcome, host_target,
    manifest_text,
};
use remotease_registry::CapabilityError;
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

const SEED: [u8; 32] = [11u8; 32];
const NEW_VERSION: &str = "9.9.9";
const TAG: &str = "v9.9.9";
const OLD_BYTES: &[u8] = b"#!/bin/sh\necho remotease-0.1.0-old\n";
const NEW_BYTES: &[u8] = b"#!/bin/sh\necho remotease-9.9.9-SENTINEL\n";

fn fixture_key() -> SigningKey {
    SigningKey::from_bytes(&SEED)
}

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

/// The tar.gz bundle `scripts/package.sh` ships: `remotease-<ver>-<triple>/remotease` at 0755.
fn bundle_tar_gz(binary: &[u8]) -> Vec<u8> {
    let member = format!("remotease-{NEW_VERSION}-x86_64-unknown-linux-gnu/remotease");
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(0o755);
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

fn artifact_name() -> String {
    let triple = host_target().expect("test host must be a release target");
    format!("remotease-{NEW_VERSION}-{triple}.tar.gz")
}

/// A fixture release server: `/update.json` plus `/<tag>/<artifact>`.
/// `artifact_hits` counts artifact downloads — proving the swap ran, or
/// proving a refusal happened before any download.
async fn serve_release(manifest: String, artifact: Vec<u8>) -> (SocketAddr, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let artifact_hits = hits.clone();
    let app = axum::Router::new()
        .route(
            "/update.json",
            get(move || {
                let body = manifest.clone();
                async move { body }
            }),
        )
        .route(
            "/{tag}/{name}",
            get(move |AxPath((_tag, _name)): AxPath<(String, String)>| {
                let bytes = artifact.clone();
                let hits = artifact_hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    bytes.into_response()
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, hits)
}

/// A [`SelfUpdate`] wired like prod but pointed at the fixture server,
/// trusting the fixture release key.
fn updater(addr: SocketAddr) -> SelfUpdate {
    SelfUpdate::with_fetch(
        Arc::new(GithubUpdateFetch::with_url(format!(
            "http://{addr}/update.json"
        ))),
        Arc::new(GithubArtifactFetch::with_base(format!("http://{addr}"))),
        fixture_key().verifying_key(),
    )
}

/// A fake exe in a temp dir — the e2e swaps a COPY, never the running
/// test binary. Returns (dir, exe path).
fn fake_exe() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let exe = dir.path().join("remotease");
    std::fs::write(&exe, OLD_BYTES).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (dir, exe)
}

fn sums_for(artifact: &[u8]) -> BTreeMap<String, String> {
    let mut sums = BTreeMap::new();
    sums.insert(artifact_name(), sha256_hex(artifact));
    sums
}

#[tokio::test]
async fn http_release_replaces_exe_and_keeps_old_in_bak() {
    let bundle = bundle_tar_gz(NEW_BYTES);
    let manifest = manifest_json(NEW_VERSION, TAG, &sums_for(&bundle), &fixture_key());
    let (addr, hits) = serve_release(manifest, bundle).await;
    let (_dir, exe) = fake_exe();

    let outcome = updater(addr).run(&exe, false).await.unwrap();
    match outcome {
        SelfUpdateOutcome::Updated { to, backup, .. } => {
            assert_eq!(to, NEW_VERSION);
            assert_eq!(
                std::fs::read(&backup).unwrap(),
                OLD_BYTES,
                ".bak keeps the old binary"
            );
        }
        other => panic!("expected Updated, got {other:?}"),
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "exactly one artifact download"
    );
    let landed = std::fs::read(&exe).unwrap();
    assert_eq!(landed, NEW_BYTES, "the exe now runs the new sentinel bytes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&exe).unwrap().permissions().mode() & 0o111,
            0o111,
            "the replaced binary stays executable"
        );
    }
}

#[tokio::test]
async fn http_release_dry_run_reports_without_downloading() {
    let bundle = bundle_tar_gz(NEW_BYTES);
    let manifest = manifest_json(NEW_VERSION, TAG, &sums_for(&bundle), &fixture_key());
    let (addr, hits) = serve_release(manifest, bundle).await;
    let (_dir, exe) = fake_exe();

    let outcome = updater(addr).run(&exe, true).await.unwrap();
    match outcome {
        SelfUpdateOutcome::Available {
            latest, artifact, ..
        } => {
            assert_eq!(latest, NEW_VERSION);
            assert_eq!(artifact, artifact_name());
        }
        other => panic!("expected Available, got {other:?}"),
    }
    assert_eq!(std::fs::read(&exe).unwrap(), OLD_BYTES);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "dry-run must not download");
}

#[tokio::test]
async fn http_release_sha_mismatch_leaves_exe_untouched() {
    // The manifest declares a sha the served bytes do not have —
    // verify-before-swap means the exe is never replaced.
    let bundle = bundle_tar_gz(NEW_BYTES);
    let mut sums = BTreeMap::new();
    sums.insert(artifact_name(), "0".repeat(64));
    let manifest = manifest_json(NEW_VERSION, TAG, &sums, &fixture_key());
    let (addr, hits) = serve_release(manifest, bundle).await;
    let (_dir, exe) = fake_exe();

    let err = updater(addr).run(&exe, false).await.unwrap_err();
    assert!(
        matches!(err, CapabilityError::Internal(ref m) if m.contains("sha256 mismatch")),
        "{err:?}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), OLD_BYTES, "exe untouched");
    assert!(!exe.with_file_name("remotease.bak").exists());
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the download ran; the hash gate stopped it"
    );
}

#[tokio::test]
async fn http_release_wrong_key_manifest_refused_before_download() {
    let bundle = bundle_tar_gz(NEW_BYTES);
    // Signed by a DIFFERENT key than the updater trusts.
    let attacker = SigningKey::from_bytes(&[13u8; 32]);
    let manifest = manifest_json(NEW_VERSION, TAG, &sums_for(&bundle), &attacker);
    let (addr, hits) = serve_release(manifest, bundle).await;
    let (_dir, exe) = fake_exe();

    let err = updater(addr).run(&exe, false).await.unwrap_err();
    assert!(
        matches!(
            err,
            CapabilityError::InvalidInput(_) | CapabilityError::Internal(_)
        ),
        "{err:?}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), OLD_BYTES, "exe untouched");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "an unverifiable manifest must never reach the artifact download"
    );
}

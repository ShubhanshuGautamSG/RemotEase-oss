//! `update.check` — the signed release-manifest check. The fetch is an
//! injected seam (no live network in tests); signature verification runs
//! against a fixture keypair, never the shipped `RELEASE_PUBKEY` — the
//! private half is a release-secret, so a test that needed it would be a
//! leak.

use std::collections::BTreeMap;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use remotease_inventory::Inventory;
use remotease_platform_caps::update::{
    UpdateCheckCapability, UpdateFetch, host_target, manifest_text, sha256sums_text,
};
use remotease_registry::{Actor, CapabilityError, NoopJobs, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::tempdir;

const SEED: [u8; 32] = [7u8; 32];

fn fixture_key() -> SigningKey {
    SigningKey::from_bytes(&SEED)
}

/// The canonical text a manifest signature covers — same input the
/// capability reconstructs from `version`, `tag`, and `sha256sums`.
fn signed_text(version: &str, tag: &str, sums: &BTreeMap<String, String>) -> Vec<u8> {
    manifest_text(version, tag, sums).into_bytes()
}

/// A signed `update.json` body for `sums`, or an unsigned/tampered one
/// when `key` is swapped or a field is post-sign edited.
fn manifest_json(
    version: &str,
    tag: &str,
    sums: &BTreeMap<String, String>,
    key: &SigningKey,
) -> String {
    let mut message = b"remotease-release-v1\0".to_vec();
    message.extend_from_slice(&signed_text(version, tag, sums));
    let sig = key.sign(&message);
    json!({
        "version": version,
        "tag": tag,
        "sha256sums": sums,
        "signature": B64.encode(sig.to_bytes()),
    })
    .to_string()
}

struct FixtureFetch(Result<String, CapabilityError>);

#[async_trait::async_trait]
impl UpdateFetch for FixtureFetch {
    async fn fetch(&self) -> Result<String, CapabilityError> {
        match &self.0 {
            Ok(body) => Ok(body.clone()),
            Err(_) => Err(CapabilityError::Internal("offline".to_string())),
        }
    }
}

async fn check(cap: UpdateCheckCapability) -> Result<Value, CapabilityError> {
    // Kept alive for the whole invoke — the registry's audit row writes
    // into the DB under `dir` after the capability returns.
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = Arc::new(
        SecretStore::open(
            &dir.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let registry = Registry::new(inventory, secrets, Arc::new(NoopJobs));
    registry.register(Arc::new(cap));
    registry
        .invoke(Actor::Human, "update.check", json!({}))
        .await
}

fn fixture_sums() -> BTreeMap<String, String> {
    let mut sums = BTreeMap::new();
    // One artifact per release target so `artifact_for_os` resolves on
    // whatever host runs the test.
    for triple in [
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
    ] {
        sums.insert(format!("remotease-9.9.9-{triple}.tar.gz"), "a".repeat(64));
    }
    sums
}

#[tokio::test]
async fn signed_manifest_reports_update() {
    let key = fixture_key();
    let cap = UpdateCheckCapability::with_fetch(
        Arc::new(FixtureFetch(Ok(manifest_json(
            "9.9.9",
            "v9.9.9",
            &fixture_sums(),
            &key,
        )))),
        key.verifying_key(),
    );
    let out = check(cap).await.unwrap();
    assert_eq!(out["current_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(out["latest_version"], "9.9.9");
    assert_eq!(out["update_available"], true);
    let artifact = &out["artifact_for_os"];
    if let Some(triple) = host_target() {
        assert_eq!(
            artifact["name"],
            format!("remotease-9.9.9-{triple}.tar.gz"),
            "artifact_for_os should pick the host triple"
        );
        assert_eq!(artifact["sha256"], "a".repeat(64));
    } else {
        assert!(artifact.is_null());
    }
}

#[tokio::test]
async fn signed_older_version_reports_no_update() {
    let key = fixture_key();
    let cap = UpdateCheckCapability::with_fetch(
        Arc::new(FixtureFetch(Ok(manifest_json(
            "0.0.1",
            "v0.0.1",
            &fixture_sums(),
            &key,
        )))),
        key.verifying_key(),
    );
    let out = check(cap).await.unwrap();
    assert_eq!(out["update_available"], false);
    assert_eq!(out["latest_version"], "0.0.1");
}

#[tokio::test]
async fn signed_same_version_reports_no_update() {
    let key = fixture_key();
    let cap = UpdateCheckCapability::with_fetch(
        Arc::new(FixtureFetch(Ok(manifest_json(
            env!("CARGO_PKG_VERSION"),
            "same",
            &fixture_sums(),
            &key,
        )))),
        key.verifying_key(),
    );
    let out = check(cap).await.unwrap();
    assert_eq!(out["update_available"], false);
}

#[tokio::test]
async fn bad_signature_is_refused() {
    // Signed by a DIFFERENT key than the one the capability trusts —
    // an untrusted publisher's manifest must never report a release.
    let other = SigningKey::from_bytes(&[9u8; 32]);
    let trusted = fixture_key();
    let cap = UpdateCheckCapability::with_fetch(
        Arc::new(FixtureFetch(Ok(manifest_json(
            "9.9.9",
            "v9.9.9",
            &fixture_sums(),
            &other,
        )))),
        trusted.verifying_key(),
    );
    let err = check(cap).await.unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "bad signature must fail closed, got {err:?}"
    );
}

#[tokio::test]
async fn tampered_sums_fail_verification() {
    let key = fixture_key();
    // Sign the real sums, then hand over a manifest whose sha256sums
    // were edited post-sign — the signature no longer covers them.
    let real = fixture_sums();
    let mut forged = real.clone();
    forged.insert(
        "remotease-9.9.9-x86_64-unknown-linux-gnu.tar.gz".into(),
        "b".repeat(64),
    );
    let mut message = b"remotease-release-v1\0".to_vec();
    message.extend_from_slice(&signed_text("9.9.9", "v9.9.9", &real));
    let sig = key.sign(&message);
    let body = json!({
        "version": "9.9.9",
        "tag": "v9.9.9",
        "sha256sums": forged,
        "signature": B64.encode(sig.to_bytes()),
    })
    .to_string();
    let cap =
        UpdateCheckCapability::with_fetch(Arc::new(FixtureFetch(Ok(body))), key.verifying_key());
    let err = check(cap).await.unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)));
}

#[tokio::test]
async fn tampered_version_or_tag_fail_verification() {
    let key = fixture_key();
    // Signed over (9.9.9, v9.9.9), then version/tag edited post-sign —
    // the fields sit inside the signed payload so the edit fails
    // verification instead of steering the update check.
    let sums = fixture_sums();
    let mut message = b"remotease-release-v1\0".to_vec();
    message.extend_from_slice(&signed_text("9.9.9", "v9.9.9", &sums));
    let sig = B64.encode(key.sign(&message).to_bytes());
    for (version, tag) in [("8.8.8", "v9.9.9"), ("9.9.9", "v8.8.8")] {
        let body = json!({
            "version": version,
            "tag": tag,
            "sha256sums": sums,
            "signature": sig,
        })
        .to_string();
        let cap = UpdateCheckCapability::with_fetch(
            Arc::new(FixtureFetch(Ok(body))),
            key.verifying_key(),
        );
        let err = check(cap).await.unwrap_err();
        assert!(
            matches!(err, CapabilityError::InvalidInput(_)),
            "edited {version}/{tag} must fail verification: {err:?}"
        );
    }
}

#[tokio::test]
async fn prerelease_versions_compare_semver() {
    let key = fixture_key();
    // A prerelease ranks below its release: 9.9.9-rc.1 < 9.9.9, so an
    // rc manifest reports no update against a released current, and a
    // release manifest reports an update against an rc current.
    let cap = UpdateCheckCapability::with_fetch(
        Arc::new(FixtureFetch(Ok(manifest_json(
            "9.9.9-rc.1",
            "v9.9.9-rc.1",
            &fixture_sums(),
            &key,
        )))),
        key.verifying_key(),
    );
    let out = check(cap).await.unwrap();
    // The check must not reject the prerelease as unparseable — the
    // dotted-numeric parser used to refuse `9.9.9-rc.1` outright — and
    // `9.9.9-rc.1` is still far newer than the current version.
    assert_eq!(out["update_available"], true);
    assert_eq!(out["latest_version"], "9.9.9-rc.1");
}

#[tokio::test]
async fn missing_or_malformed_signature_is_refused() {
    let key = fixture_key();
    for body in [
        // no signature at all
        json!({"version": "9.9.9", "tag": "v9.9.9", "sha256sums": fixture_sums()}).to_string(),
        // not base64
        json!({"version": "9.9.9", "tag": "v9.9.9", "sha256sums": fixture_sums(),
               "signature": "!!!not-base64!!!"})
        .to_string(),
        // not JSON
        "definitely not json".to_string(),
    ] {
        let cap = UpdateCheckCapability::with_fetch(
            Arc::new(FixtureFetch(Ok(body))),
            key.verifying_key(),
        );
        let err = check(cap).await.unwrap_err();
        assert!(
            matches!(err, CapabilityError::InvalidInput(_)),
            "malformed manifest must be refused: {err:?}"
        );
    }
}

#[tokio::test]
async fn unparseable_version_is_refused() {
    let key = fixture_key();
    let cap = UpdateCheckCapability::with_fetch(
        Arc::new(FixtureFetch(Ok(manifest_json(
            "not-a-version",
            "vX",
            &fixture_sums(),
            &key,
        )))),
        key.verifying_key(),
    );
    let err = check(cap).await.unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)));
}

#[tokio::test]
async fn offline_is_a_typed_error() {
    let key = fixture_key();
    let cap = UpdateCheckCapability::with_fetch(
        Arc::new(FixtureFetch(Err(CapabilityError::Internal(
            "offline".into(),
        )))),
        key.verifying_key(),
    );
    let err = check(cap).await.unwrap_err();
    assert!(matches!(err, CapabilityError::Internal(_)));
}

#[tokio::test]
async fn update_check_is_registered() {
    let names: Vec<&str> = remotease_platform_caps::capabilities()
        .iter()
        .map(|c| c.name())
        .collect();
    assert!(names.contains(&"update.check"), "registered: {names:?}");
}

#[test]
fn sha256sums_text_is_sorted_and_newline_terminated() {
    let mut sums = BTreeMap::new();
    // Name order (a < b) deliberately differs from line order (11 < 22):
    // canonical form sorts the rendered `<sha>  <name>` lines, matching
    // the release script's `LC_ALL=C sort`.
    sums.insert("a.tar.gz".to_string(), "22".to_string());
    sums.insert("b.tar.gz".to_string(), "11".to_string());
    assert_eq!(sha256sums_text(&sums), "11  b.tar.gz\n22  a.tar.gz\n");
}

#[test]
fn release_pubkey_decodes() {
    // The committed trust root must be a real base64 ed25519 key —
    // a mangled docs/release-pubkey.txt would brick every update check.
    let bytes = B64
        .decode(remotease_platform_caps::update::RELEASE_PUBKEY.trim())
        .unwrap();
    assert_eq!(bytes.len(), 32);
    VerifyingKey::from_bytes(&bytes.try_into().unwrap()).unwrap();
}

//! `plugins-index` schema + verifier — the signed plugin catalog.
//!
//! Fixture keypairs only: the index is signed by the same release key
//! as `update.json`, whose private half is a release secret — a test
//! that needed it would be a leak. No network anywhere in this file.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signer, SigningKey};
use remotease_platform_caps::plugin_index::{
    PluginIndexEntry, canonical_index_json, index_sig_message, verify_index,
};
use remotease_registry::CapabilityError;
use serde_json::json;

const SEED: [u8; 32] = [7u8; 32];

fn fixture_key() -> SigningKey {
    SigningKey::from_bytes(&SEED)
}

/// One valid catalog entry — tests clone and break a single field to
/// exercise each validation rule.
fn entry() -> PluginIndexEntry {
    PluginIndexEntry {
        id: "vps-harden".to_string(),
        name: "VPS Harden".to_string(),
        version: "1.2.3".to_string(),
        publisher: "remotease".to_string(),
        wasm_url: "https://example.com/plugins/vps-harden-1.2.3.wasm".to_string(),
        wasm_sha256: "a".repeat(64),
        sig: "remotease:c2ln".to_string(),
        abi: 1,
        required_caps: vec!["ssh.exec".to_string()],
        description: "Hardens a fresh VPS".to_string(),
        homepage: None,
    }
}

/// `"<key-id>:<base64-ed25519>"` over the canonical index bytes — the
/// signature shape `plugins-index.json` carries.
fn sign_index(key: &SigningKey, generated_at: i64, entries: &[PluginIndexEntry]) -> String {
    let sig = key.sign(&index_sig_message(generated_at, entries));
    format!("release:{}", B64.encode(sig.to_bytes()))
}

/// A well-formed, correctly signed `plugins-index.json` body.
fn signed_body(key: &SigningKey, generated_at: i64, entries: &[PluginIndexEntry]) -> String {
    json!({
        "generated_at": generated_at,
        "entries": entries,
        "signature": sign_index(key, generated_at, entries),
    })
    .to_string()
}

#[test]
fn roundtrip_sign_and_verify() {
    let key = fixture_key();
    let entries = vec![entry()];
    let body = signed_body(&key, 1_700_000_000, &entries);
    let index = verify_index(body.as_bytes(), &key.verifying_key()).unwrap();
    assert_eq!(index.generated_at, 1_700_000_000);
    assert_eq!(index.entries, entries);
    assert!(
        index.signature.starts_with("release:"),
        "signature keeps its <key-id>: prefix verbatim"
    );
}

#[test]
fn canonical_json_is_byte_sorted_and_signature_free() {
    // The signed bytes are the compact JSON of `generated_at` +
    // `entries` with every object's keys byte-sorted — the
    // `signature` field is never inside them. Pin the exact form so a
    // generator (the index tooling) cannot drift from the verifier.
    let entries = vec![entry()];
    let canonical = canonical_index_json(42, &entries);
    let parsed: serde_json::Value = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed["generated_at"], 42);
    assert_eq!(parsed["entries"][0]["id"], "vps-harden");
    assert!(!canonical.contains("\"signature\""));
    // Key order is byte-sorted, not struct order: `description` < `homepage` < `id` < ...
    let first_entry = canonical.split('{').nth(2).unwrap();
    let desc = first_entry.find("\"description\"").unwrap();
    let id = first_entry.find("\"id\"").unwrap();
    let name = first_entry.find("\"name\"").unwrap();
    let publisher = first_entry.find("\"publisher\"").unwrap();
    assert!(desc < id && id < name && name < publisher, "{first_entry}");
}

#[test]
fn tampered_entry_is_rejected() {
    let key = fixture_key();
    let entries = vec![entry()];
    // Sign the real entries, then hand over a body whose entry was
    // edited post-sign — the signature no longer covers it.
    let mut forged = json!({
        "generated_at": 1_700_000_000,
        "entries": entries,
        "signature": sign_index(&key, 1_700_000_000, &[entry()]),
    });
    forged["entries"][0]["wasm_url"] = json!("https://evil.example.com/x.wasm");
    let err = verify_index(forged.to_string().as_bytes(), &key.verifying_key()).unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)), "{err:?}");
}

#[test]
fn wrong_domain_is_rejected() {
    // A signature made under the release-manifest domain must never
    // verify as an index signature — domains cannot be transplanted.
    let key = fixture_key();
    let entries = vec![entry()];
    let canonical = canonical_index_json(1_700_000_000, &entries);
    let mut message = b"remotease-release-v1\0".to_vec();
    message.extend_from_slice(canonical.as_bytes());
    let sig = key.sign(&message);
    let body = json!({
        "generated_at": 1_700_000_000,
        "entries": entries,
        "signature": format!("release:{}", B64.encode(sig.to_bytes())),
    })
    .to_string();
    let err = verify_index(body.as_bytes(), &key.verifying_key()).unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)), "{err:?}");
}

#[test]
fn wrong_key_is_rejected() {
    // A well-formed index signed by a DIFFERENT key than the trusted
    // release key fails closed — the caller never sees its entries.
    let other = SigningKey::from_bytes(&[9u8; 32]);
    let trusted = fixture_key();
    let body = signed_body(&other, 1_700_000_000, &[entry()]);
    let err = verify_index(body.as_bytes(), &trusted.verifying_key()).unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)), "{err:?}");
}

#[test]
fn missing_or_malformed_signature_is_rejected() {
    let key = fixture_key();
    let entries = vec![entry()];
    for body in [
        // no signature field at all
        json!({"generated_at": 1, "entries": entries}).to_string(),
        // empty
        json!({"generated_at": 1, "entries": entries, "signature": ""}).to_string(),
        // missing the <key-id>: prefix
        json!({"generated_at": 1, "entries": entries,
               "signature": B64.encode([0u8; 64])})
        .to_string(),
        // not base64 after the prefix
        json!({"generated_at": 1, "entries": entries, "signature": "release:!!!"}).to_string(),
        // base64 that is not an ed25519 signature
        json!({"generated_at": 1, "entries": entries, "signature": "release:AAE="}).to_string(),
        // not JSON
        "definitely not json".to_string(),
    ] {
        let err = verify_index(body.as_bytes(), &key.verifying_key()).unwrap_err();
        assert!(
            matches!(err, CapabilityError::InvalidInput(_)),
            "malformed index must be refused: {err:?} (body: {body})"
        );
    }
}

/// A correctly-signed index whose entry carries one invalid field is
/// still refused — the release key signing it does not make garbage
/// usable (validation runs after the signature gate).
#[test]
fn per_field_validation_errors() {
    let key = fixture_key();
    type Case = (&'static str, fn(&mut PluginIndexEntry));
    let cases: Vec<Case> = vec![
        ("uppercase id", |e| e.id = "VpsHarden".to_string()),
        ("leading-dash id", |e| e.id = "-vps".to_string()),
        ("underscore id", |e| e.id = "vps_harden".to_string()),
        ("empty id", |e| e.id = String::new()),
        ("non-semver version", |e| e.version = "one.two".to_string()),
        ("partial version", |e| e.version = "1.2".to_string()),
        ("short sha256", |e| e.wasm_sha256 = "a".repeat(63)),
        ("non-hex sha256", |e| e.wasm_sha256 = "z".repeat(64)),
        ("publisher with ':'", |e| e.publisher = "a:b".to_string()),
        ("blank publisher", |e| e.publisher = "  ".to_string()),
        ("http url", |e| {
            e.wasm_url = "http://example.com/x.wasm".to_string();
        }),
        ("non-url wasm_url", |e| e.wasm_url = "notaurl".to_string()),
    ];
    for (name, mutate) in cases {
        let mut bad = entry();
        mutate(&mut bad);
        // The index is SIGNED over the invalid entry — verification
        // passes, so only per-field validation can reject it.
        let body = signed_body(&key, 1, &[bad]);
        let err = verify_index(body.as_bytes(), &key.verifying_key()).unwrap_err();
        assert!(
            matches!(err, CapabilityError::InvalidInput(_)),
            "{name} must be refused: {err:?}"
        );
    }
}

#[test]
fn valid_variants_accepted() {
    let key = fixture_key();
    let mut e = entry();
    // ids may be pure digits/dashes after an alphanumeric start;
    // semver carries pre-release + build metadata; homepage optional.
    e.id = "a1-2".to_string();
    e.version = "0.1.0-rc.1+build.5".to_string();
    e.homepage = Some("https://example.com".to_string());
    let mut digit = entry();
    digit.id = "9lives".to_string();
    let body = signed_body(&key, 1, &[e, digit]);
    let index = verify_index(body.as_bytes(), &key.verifying_key()).unwrap();
    assert_eq!(index.entries.len(), 2);
    assert_eq!(
        index.entries[0].homepage.as_deref(),
        Some("https://example.com")
    );
}

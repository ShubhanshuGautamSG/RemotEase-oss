//! `plugin_consents` store (M8 T1): consent is keyed on
//! `(plugin_id, wasm_sha256)` — a row records which wasm bytes and which
//! `required_caps` a human approved, and a changed `.wasm` no longer
//! matches the stored digest.

use remotease_inventory::{Inventory, PluginConsent, wasm_sha256};

fn consent(plugin_id: &str, sha: &str) -> PluginConsent {
    PluginConsent {
        plugin_id: plugin_id.to_string(),
        wasm_sha256: sha.to_string(),
        caps_json: "[\"platform.echo\"]".to_string(),
        granted_at: 1_700_000_000,
        granted_by: "human".to_string(),
        revoked: false,
    }
}

#[tokio::test]
async fn plugin_consents_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let store = inventory.plugin_consents();

    assert!(store.get("hello").await.unwrap().is_none());
    assert!(store.list().await.unwrap().is_empty());

    store.grant(&consent("hello", "sha-one")).await.unwrap();
    let got = store.get("hello").await.unwrap().expect("row after grant");
    assert_eq!(got.plugin_id, "hello");
    assert_eq!(got.wasm_sha256, "sha-one");
    assert_eq!(got.caps_json, "[\"platform.echo\"]");
    assert_eq!(got.granted_at, 1_700_000_000);
    assert_eq!(got.granted_by, "human");

    // Re-granting under the same plugin id replaces the row — the
    // upgrade re-consent path writes a fresh digest.
    let mut reconsent = consent("hello", "sha-two");
    reconsent.granted_at = 1_700_000_100;
    store.grant(&reconsent).await.unwrap();
    let got = store.get("hello").await.unwrap().unwrap();
    assert_eq!(got.wasm_sha256, "sha-two");
    assert_eq!(got.granted_at, 1_700_000_100);
    assert_eq!(store.list().await.unwrap().len(), 1);

    // Revoke leaves a durable tombstone — the row remains with
    // `revoked` set so the gate keeps denying activation.
    store.revoke("hello", "human", 1_700_000_200).await.unwrap();
    let tombstone = store.get("hello").await.unwrap().expect("tombstone");
    assert!(tombstone.revoked);
    assert_eq!(tombstone.wasm_sha256, "sha-two"); // grant fields survive
    // Revoking an absent plugin creates the tombstone — a plugin whose
    // empty required_caps never held a grant still stays denied.
    store
        .revoke("ghost", "agent:x", 1_700_000_300)
        .await
        .unwrap();
    let ghost = store.get("ghost").await.unwrap().expect("ghost tombstone");
    assert!(ghost.revoked);
    assert_eq!(ghost.granted_by, "agent:x");
    // A fresh grant clears the tombstone.
    store.grant(&consent("hello", "sha-three")).await.unwrap();
    assert!(!store.get("hello").await.unwrap().unwrap().revoked);
}

#[tokio::test]
async fn plugin_consents_list_covers_every_granted_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let store = inventory.plugin_consents();

    store.grant(&consent("a", "sha-a")).await.unwrap();
    store.grant(&consent("b", "sha-b")).await.unwrap();
    let mut ids: Vec<String> = store
        .list()
        .await
        .unwrap()
        .iter()
        .map(|c| c.plugin_id.clone())
        .collect();
    ids.sort();
    assert_eq!(ids, ["a", "b"]);
}

#[test]
fn wasm_sha256_is_the_hex_digest_of_file_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    std::fs::write(&path, b"bytes-one").unwrap();

    let sha = wasm_sha256(&path).unwrap();
    assert_eq!(sha.len(), 64);
    assert!(sha.chars().all(|c| c.is_ascii_hexdigit()));
    // Deterministic for identical bytes.
    assert_eq!(sha, wasm_sha256(&path).unwrap());

    std::fs::write(&path, b"bytes-two").unwrap();
    assert_ne!(sha, wasm_sha256(&path).unwrap());
}

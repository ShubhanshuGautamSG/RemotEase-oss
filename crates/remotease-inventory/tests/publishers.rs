//! `publishers` store (M9 T2): the public-key trust root for plugin
//! signatures. A row records which ed25519 verifying key a human trusted
//! for one publisher name — the key `<name>.wasm.sig` sidecars verify
//! against. The store is the last line of validation: names that cannot
//! round-trip through the `<publisher>:<sig>` format and strings that
//! are not real ed25519 keys must never persist.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use remotease_inventory::{Inventory, InventoryError, Publisher};

/// A real base64 ed25519 verifying key, seeded by `seed`.
fn pubkey_for(seed: u8) -> String {
    let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
    B64.encode(key.verifying_key().to_bytes())
}

fn publisher(name: &str, pubkey: &str) -> Publisher {
    Publisher {
        name: name.to_string(),
        pubkey: pubkey.to_string(),
        added_by: Some("human".to_string()),
        added_at: Some(1_700_000_000),
    }
}

#[tokio::test]
async fn publishers_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let store = inventory.publishers();

    assert!(store.get("alice").await.unwrap().is_none());
    assert!(store.list().await.unwrap().is_empty());

    store
        .add(&publisher("alice", &pubkey_for(1)))
        .await
        .unwrap();
    let got = store.get("alice").await.unwrap().expect("row after add");
    assert_eq!(got.name, "alice");
    assert_eq!(got.pubkey, pubkey_for(1));
    assert_eq!(got.added_by.as_deref(), Some("human"));
    assert_eq!(got.added_at, Some(1_700_000_000));

    // Re-adding under the same name replaces the row — rotating a
    // publisher's key is an explicit re-add.
    store
        .add(&publisher("alice", &pubkey_for(2)))
        .await
        .unwrap();
    assert_eq!(
        store.get("alice").await.unwrap().unwrap().pubkey,
        pubkey_for(2)
    );

    store.add(&publisher("bob", &pubkey_for(3))).await.unwrap();
    let listed = store.list().await.unwrap();
    let names: Vec<&str> = listed.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["alice", "bob"]);

    // Remove reports whether a row existed.
    assert!(store.remove("alice").await.unwrap());
    assert!(!store.remove("alice").await.unwrap());
    assert!(store.get("alice").await.unwrap().is_none());

    // The sibling accessor reaches the same table — the plugin manager
    // only ever holds the consent store.
    let sibling = inventory.plugin_consents().publishers();
    assert_eq!(
        sibling.get("bob").await.unwrap().unwrap().pubkey,
        pubkey_for(3)
    );
}

#[tokio::test]
async fn publishers_reject_non_keys_and_unusable_names() {
    let dir = tempfile::tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let store = inventory.publishers();

    // Anything that is not a base64 32-byte ed25519 verifying key is
    // refused — the trust root must never persist strings the verifier
    // cannot parse.
    let short_key = B64.encode([0u8; 16]);
    for bad_pubkey in ["pk-1", "not base64!!!", short_key.as_str(), ""] {
        let err = store
            .add(&publisher("alice", bad_pubkey))
            .await
            .unwrap_err();
        assert!(
            matches!(err, InventoryError::InvalidPublisher(_)),
            "pubkey {bad_pubkey:?}: {err}"
        );
    }

    // Names that can never round-trip through `<publisher>:<sig>` are
    // refused: blank, untrimmed, or containing the field separator.
    for bad_name in ["", " ", " alice", "alice ", "a:b", ":x"] {
        let err = store
            .add(&publisher(bad_name, &pubkey_for(1)))
            .await
            .unwrap_err();
        assert!(
            matches!(err, InventoryError::InvalidPublisher(_)),
            "name {bad_name:?}: {err}"
        );
    }

    // Nothing invalid persisted.
    assert!(store.list().await.unwrap().is_empty());
}

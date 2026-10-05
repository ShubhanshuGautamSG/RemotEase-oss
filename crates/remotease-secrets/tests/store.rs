use remotease_secrets::{SecretKind, SecretStore, SecretsError};
use secrecy::SecretString;
use tempfile::tempdir;

fn pass(s: &str) -> SecretString {
    SecretString::from(s.to_owned())
}

#[test]
fn put_list_resolve_delete_round_trip() {
    let dir = tempdir().unwrap();
    let store = SecretStore::open(dir.path(), &pass("hunter2")).unwrap();

    let material = b"s3cret-material-0123456789";
    let r = store.put(SecretKind::Password, material).unwrap();
    assert!(!r.0.is_empty());

    let metas = store.list();
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].secret_ref, r);
    assert_eq!(metas[0].kind, SecretKind::Password);

    // Metadata must never carry material — even when serialized.
    let meta_json = serde_json::to_string(&metas[0]).unwrap();
    assert!(!meta_json.contains("s3cret"));

    #[cfg(feature = "resolver")]
    {
        let resolved = store.resolve(&r).unwrap();
        assert_eq!(&*resolved, material);

        store.delete(&r).unwrap();
        assert!(store.resolve(&r).is_err());
        assert!(store.list().is_empty());
    }

    #[cfg(not(feature = "resolver"))]
    {
        store.delete(&r).unwrap();
        assert!(store.list().is_empty());
    }
}

#[test]
fn secrets_survive_reopen() {
    let dir = tempdir().unwrap();
    let r = {
        let store = SecretStore::open(dir.path(), &pass("pw")).unwrap();
        store.put(SecretKind::SshKey, b"private-key-bytes").unwrap()
    };

    let store = SecretStore::open(dir.path(), &pass("pw")).unwrap();
    assert!(store.list().iter().any(|m| m.secret_ref == r));

    #[cfg(feature = "resolver")]
    assert_eq!(&*store.resolve(&r).unwrap(), b"private-key-bytes");
}

#[test]
fn wrong_passphrase_errors_not_panics() {
    let dir = tempdir().unwrap();
    let store = SecretStore::open(dir.path(), &pass("correct")).unwrap();
    store.put(SecretKind::Password, b"data").unwrap();
    drop(store);

    assert!(SecretStore::open(dir.path(), &pass("wrong")).is_err());
}

#[test]
fn second_open_of_same_store_errors() {
    let dir = tempdir().unwrap();
    let _store = SecretStore::open(dir.path(), &pass("pw")).unwrap();

    // A second store on the same secrets.age — same process or another — must
    // be rejected: concurrent persists would silently lose index updates.
    let err = SecretStore::open(dir.path(), &pass("pw")).err().unwrap();
    assert!(matches!(err, SecretsError::Locked));
}

#[test]
#[cfg(unix)]
fn failed_persist_rolls_back_in_memory_index() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let store = SecretStore::open(dir.path(), &pass("pw")).unwrap();
    let first = store.put(SecretKind::Password, b"kept").unwrap();

    // Read-only dir: persists cannot write, so put/delete must fail — and the
    // in-memory index must roll back to the last durable state.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();

    assert!(store.put(SecretKind::Token, b"transient").is_err());
    assert!(store.delete(&first).is_err());

    let metas = store.list();
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].secret_ref, first);
    #[cfg(feature = "resolver")]
    assert_eq!(&*store.resolve(&first).unwrap(), b"kept");

    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn blob_file_is_not_plaintext() {
    let dir = tempdir().unwrap();
    let store = SecretStore::open(dir.path(), &pass("pw")).unwrap();
    store
        .put(SecretKind::Password, b"canary-secret-value")
        .unwrap();
    drop(store);

    let blob = std::fs::read(dir.path().join("secrets.age")).unwrap();
    assert!(
        std::str::from_utf8(&blob)
            .map(|s| !s.contains("canary-secret-value"))
            .unwrap_or(true)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("secrets.age"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

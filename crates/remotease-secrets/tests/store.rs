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

/// Handlers share one `Arc<SecretStore>` and call it from `spawn_blocking`
/// threads, so concurrent puts are normal (two imports at once). Every
/// acknowledged put must be on disk afterwards, and the blob must still
/// decrypt — not be a torn write or a stale snapshot that lost an update.
#[test]
fn concurrent_puts_are_all_durable_and_the_blob_stays_valid() {
    use std::sync::Arc;
    const THREADS: usize = 6;
    const PER_THREAD: usize = 3;

    let dir = tempdir().unwrap();
    let store = Arc::new(SecretStore::open(dir.path(), &pass("pw")).unwrap());
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                (0..PER_THREAD)
                    .map(|i| {
                        store
                            .put(SecretKind::Token, format!("t{t}-{i}").as_bytes())
                            .unwrap()
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let refs: Vec<_> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    assert_eq!(refs.len(), THREADS * PER_THREAD);
    assert_eq!(store.list().len(), THREADS * PER_THREAD);
    drop(store);

    let reopened = SecretStore::open(dir.path(), &pass("pw"))
        .expect("the blob must still decrypt after concurrent writes");
    let on_disk: std::collections::BTreeSet<_> =
        reopened.list().into_iter().map(|m| m.secret_ref).collect();
    for r in &refs {
        assert!(on_disk.contains(r), "acknowledged put {r} was lost");
    }
}

/// `put`/`delete` mutate the in-memory index, release the index mutex, then
/// call `persist()`; only `persist()`'s snapshot-encrypt-write is serialized
/// by `write_lock`. If one `put`'s `persist()` fails while a *concurrent*
/// `put`'s `persist()` succeeds and captures a snapshot that still contains
/// the first put's (about-to-be-rolled-back) entry, the first put's rollback
/// only fixes the in-memory index — the durable snapshot on disk still has
/// the entry that was supposedly never committed.
///
/// Reproduced deterministically (no sleeps) via
/// `remotease_secrets::test_hooks::PersistFailpoint`:
///   1. Both `put` calls insert into the in-memory index (fast, no
///      synchronization needed — this always happens before either calls
///      `persist()`).
///   2. Both `persist()` calls rendezvous at `PersistFailpoint::new(2)`'s
///      internal barrier *before* either touches `write_lock` — so by the
///      time either proceeds, both inserts above are guaranteed visible.
///   3. The thread marked via `force_persist_failure_on_this_thread()`
///      blocks *again* (on a success signal) instead of proceeding to the
///      real write.
///   4. The other thread proceeds, snapshotting the index — which still
///      contains the to-be-failed entry, since that thread hasn't rolled
///      back yet (it's blocked in step 3) — and writes it durably to disk.
///   5. Only once that write is durable does the blocked thread get
///      unblocked, return its forced error, and trigger its caller's
///      rollback: the entry disappears from the in-memory index, but it is
///      already durably on disk from step 4's snapshot.
#[test]
fn failed_concurrent_put_is_not_durable() {
    use remotease_secrets::test_hooks::{PersistFailpoint, force_persist_failure_on_this_thread};
    use std::sync::Arc;

    let dir = tempdir().unwrap();
    let failpoint = PersistFailpoint::new(2);
    let store = Arc::new(
        SecretStore::open_with_persist_failpoint(dir.path(), &pass("pw"), failpoint).unwrap(),
    );

    let failing = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            force_persist_failure_on_this_thread();
            store.put(SecretKind::Password, b"will-fail-material")
        })
    };
    let succeeding = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || store.put(SecretKind::Token, b"will-succeed-material"))
    };

    let fail_result = failing.join().unwrap();
    let succeed_result = succeeding.join().unwrap();

    assert!(
        fail_result.is_err(),
        "the failpoint-forced persist must surface as an error to its caller"
    );
    let succeed_ref = succeed_result.expect("the non-forced persist must succeed");

    // In-memory: only the succeeding put should be visible. The store
    // started empty, so any extra entry can only be the rolled-back one.
    let metas = store.list();
    assert_eq!(
        metas.len(),
        1,
        "the failed put's entry must not be visible in the live in-memory index: {metas:?}",
    );
    assert_eq!(metas[0].secret_ref, succeed_ref);

    drop(store);

    // Durable: reopening must agree with the in-memory view above. This is
    // the actual race under test — in-memory-only correctness isn't enough;
    // the snapshot that made it to disk must agree with the index that
    // follows from the acknowledged results of put().
    let reopened = SecretStore::open(dir.path(), &pass("pw")).unwrap();
    let on_disk = reopened.list();
    assert_eq!(
        on_disk.len(),
        1,
        "the failed put must not be durable, but the concurrent successful \
         persist captured it in its snapshot before the rollback happened: {on_disk:?}",
    );
    assert_eq!(on_disk[0].secret_ref, succeed_ref);
}

#[test]
fn concurrent_put_and_delete_do_not_resurrect_or_lose_entries() {
    use std::sync::Arc;
    let dir = tempdir().unwrap();
    let store = Arc::new(SecretStore::open(dir.path(), &pass("pw")).unwrap());
    let doomed: Vec<_> = (0..4)
        .map(|i| {
            store
                .put(SecretKind::Password, format!("old{i}").as_bytes())
                .unwrap()
        })
        .collect();

    let deleter = {
        let store = Arc::clone(&store);
        let doomed = doomed.clone();
        std::thread::spawn(move || {
            for r in &doomed {
                store.delete(r).unwrap();
            }
        })
    };
    let putter = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            (0..4)
                .map(|i| {
                    store
                        .put(SecretKind::Token, format!("new{i}").as_bytes())
                        .unwrap()
                })
                .collect::<Vec<_>>()
        })
    };
    deleter.join().unwrap();
    let kept = putter.join().unwrap();
    drop(store);

    let reopened = SecretStore::open(dir.path(), &pass("pw")).unwrap();
    let on_disk: std::collections::BTreeSet<_> =
        reopened.list().into_iter().map(|m| m.secret_ref).collect();
    for r in &doomed {
        assert!(!on_disk.contains(r), "deleted secret {r} came back");
    }
    for r in &kept {
        assert!(on_disk.contains(r), "put {r} was lost");
    }
}

//! The inventory is one SQLite file shared by the web server, the MCP agent
//! sessions, and the job runner. Read-then-write transactions that start
//! deferred fail with "database is locked" when another connection commits
//! in between (busy_timeout does not apply to that upgrade), so concurrent
//! callers must all succeed and leave consistent rows.

use remotease_inventory::{Inventory, NewBacklogEntry};

fn entry(title: &str) -> NewBacklogEntry {
    NewBacklogEntry {
        session: "01SESSION".to_string(),
        title: title.to_string(),
        goal: "g".to_string(),
        why_missing: "w".to_string(),
        tried: vec![],
        priority: None,
    }
}

async fn open() -> (tempfile::TempDir, Inventory) {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    (dir, inv)
}

/// Many agents file the same missing capability at once: every call
/// succeeds, exactly one row exists, and `seen` counts every call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_suggestions_of_one_title_all_succeed_and_count() {
    const N: usize = 24;
    let (_d, inv) = open().await;
    let handles: Vec<_> = (0..N)
        .map(|_| {
            let store = inv.backlog();
            tokio::spawn(async move { store.suggest(&entry("Order pizza")).await })
        })
        .collect();
    let mut created = 0;
    for h in handles {
        let (_, was_created) = h
            .await
            .unwrap()
            .expect("a concurrent suggest must not fail");
        created += usize::from(was_created);
    }
    assert_eq!(created, 1, "exactly one call creates the row");
    let rows = inv.backlog().list(None).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].seen as usize, N);
}

/// Distinct titles in parallel, interleaved with exports that flip rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_suggest_and_export_do_not_fail_or_lose_rows() {
    const N: usize = 20;
    let (_d, inv) = open().await;
    let mut handles = Vec::new();
    for i in 0..N {
        let store = inv.backlog();
        handles.push(tokio::spawn(async move {
            store
                .suggest(&entry(&format!("capability {i}")))
                .await
                .map(|_| ())
        }));
        let store = inv.backlog();
        handles.push(tokio::spawn(
            async move { store.export(None).await.map(|_| ()) },
        ));
    }
    for h in handles {
        h.await
            .unwrap()
            .expect("no call may fail with a lock error");
    }
    assert_eq!(inv.backlog().list(None).await.unwrap().len(), N);
}

/// Activity notes insert and prune in one transaction; many agents ending
/// their sessions together must all be recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_activity_notes_are_all_recorded() {
    const N: usize = 20;
    let (_d, inv) = open().await;
    let handles: Vec<_> = (0..N)
        .map(|i| {
            let store = inv.activity();
            tokio::spawn(async move {
                store
                    .add_note("human", &format!("note {i}"), &[], "done")
                    .await
            })
        })
        .collect();
    for h in handles {
        h.await.unwrap().expect("a concurrent note must not fail");
    }
    assert_eq!(inv.activity().notes(100, None).await.unwrap().len(), N);
}

/// App-scoped kv writes from many tasks to one key: all succeed, last wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_kv_writes_to_one_key_all_succeed() {
    let (_d, inv) = open().await;
    let handles: Vec<_> = (0..24)
        .map(|i| {
            let kv = inv.kv("app");
            tokio::spawn(async move { kv.set("k", i).await })
        })
        .collect();
    for h in handles {
        h.await.unwrap().expect("a concurrent kv set must not fail");
    }
    let v: i64 = inv.kv("app").get("k").await.unwrap().unwrap();
    assert!((0..24).contains(&v));
}

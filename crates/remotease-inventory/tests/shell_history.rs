//! `shell_history` store: metadata of shells started from Remotease so the
//! UI can offer "reopen". Names are user/agent text — sanitised and bounded.

use remotease_inventory::{Inventory, NewShellHistory, SHELL_HISTORY_MAX_ROWS};

fn new(name: &str) -> NewShellHistory {
    NewShellHistory {
        name: name.to_string(),
        cli: "claude".to_string(),
        cwd: Some("/home/me/proj".to_string()),
        vps_id: None,
        operator: false,
    }
}

async fn open() -> (tempfile::TempDir, Inventory) {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    (dir, inv)
}

#[tokio::test]
async fn record_then_list_newest_first() {
    let (_d, inv) = open().await;
    let store = inv.shell_history();
    let a = store.record(&new("Claude · a")).await.unwrap();
    let b = store.record(&new("Claude · b")).await.unwrap();
    let rows = store.list().await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![b.id, a.id]
    );
    assert_eq!(rows[0].cwd.as_deref(), Some("/home/me/proj"));
    assert!(rows[0].ended_at.is_none());
}

#[tokio::test]
async fn rename_end_touch_and_delete() {
    let (_d, inv) = open().await;
    let store = inv.shell_history();
    let a = store.record(&new("old")).await.unwrap();
    store.rename(a.id, "  new\u{7}name ").await.unwrap();
    store.mark_ended(a.id).await.unwrap();
    let row = store.get(a.id).await.unwrap().unwrap();
    assert_eq!(row.name, "newname");
    assert!(row.ended_at.is_some());
    store.touch(a.id).await.unwrap();
    assert!(store.get(a.id).await.unwrap().unwrap().ended_at.is_none());
    assert!(store.delete(a.id).await.unwrap());
    assert!(!store.delete(a.id).await.unwrap());
    assert!(store.get(a.id).await.unwrap().is_none());
}

#[tokio::test]
async fn blank_name_rejected_and_long_name_capped() {
    let (_d, inv) = open().await;
    let store = inv.shell_history();
    assert!(store.record(&new("   ")).await.is_err());
    let r = store.record(&new(&"x".repeat(500))).await.unwrap();
    assert!(r.name.chars().count() <= 80);
}

#[tokio::test]
async fn history_is_capped() {
    let (_d, inv) = open().await;
    let store = inv.shell_history();
    for i in 0..(SHELL_HISTORY_MAX_ROWS + 5) {
        store.record(&new(&format!("s{i}"))).await.unwrap();
    }
    assert_eq!(store.list().await.unwrap().len(), SHELL_HISTORY_MAX_ROWS);
}

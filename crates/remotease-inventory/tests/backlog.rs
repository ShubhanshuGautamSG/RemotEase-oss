//! `backlog` store: agent-written text is untrusted, so the store dedupes,
//! sanitises and bounds it, and export flips `open` rows to `exported`.

use remotease_inventory::{
    BACKLOG_MAX_ROWS, BacklogStatus, Inventory, InventoryError, NewBacklogEntry,
};

fn entry(title: &str) -> NewBacklogEntry {
    NewBacklogEntry {
        session: "01SESSION".to_string(),
        title: title.to_string(),
        goal: "order a pizza".to_string(),
        why_missing: "no food capability".to_string(),
        tried: vec!["vps.list".to_string()],
        priority: Some("low".to_string()),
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
async fn duplicate_titles_bump_seen_instead_of_adding_rows() {
    let (_d, inv) = open().await;
    let store = inv.backlog();

    let (first, created) = store.suggest(&entry("Order pizza")).await.unwrap();
    assert!(created);
    assert_eq!(first.seen, 1);

    let mut again = entry("  ORDER PIZZA ");
    again.goal = "different wording".to_string();
    let (second, created) = store.suggest(&again).await.unwrap();
    assert!(!created);
    assert_eq!(second.id, first.id);
    assert_eq!(second.seen, 2);
    assert_eq!(second.goal, "order a pizza", "first write wins on wording");
    assert_eq!(store.list(None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn text_is_sanitised_and_capped() {
    let (_d, inv) = open().await;
    let store = inv.backlog();

    let mut e = entry("bad\u{1b}[31m title\nsecond line");
    e.goal = format!("line one\nline two\u{0}{}", "x".repeat(5000));
    e.tried = (0..50).map(|i| format!("cap.{i}")).collect();
    let (got, _) = store.suggest(&e).await.unwrap();

    assert!(!got.title.chars().any(char::is_control), "{:?}", got.title);
    assert!(got.title.chars().count() <= 120);
    assert!(got.goal.contains('\n'), "long text keeps newlines");
    assert!(!got.goal.contains('\u{0}'));
    assert_eq!(got.goal.chars().count(), 2000);
    assert_eq!(got.tried.len(), 20);
}

#[tokio::test]
async fn rejects_blank_fields_and_unknown_priority() {
    let (_d, inv) = open().await;
    let store = inv.backlog();

    let mut e = entry("ok");
    e.goal = "   ".to_string();
    assert!(matches!(
        store.suggest(&e).await.unwrap_err(),
        InventoryError::InvalidBacklog(_)
    ));

    let mut e = entry("ok");
    e.priority = Some("urgent!!".to_string());
    assert!(matches!(
        store.suggest(&e).await.unwrap_err(),
        InventoryError::InvalidBacklog(_)
    ));
}

#[tokio::test]
async fn table_size_is_bounded() {
    let (_d, inv) = open().await;
    let store = inv.backlog();
    for i in 0..BACKLOG_MAX_ROWS {
        store.suggest(&entry(&format!("idea {i}"))).await.unwrap();
    }
    let err = store.suggest(&entry("one too many")).await.unwrap_err();
    assert!(matches!(err, InventoryError::InvalidBacklog(_)), "{err}");
    // A repeat of an existing title still works when full.
    store.suggest(&entry("idea 3")).await.unwrap();
}

#[tokio::test]
async fn export_marks_open_rows_exported_and_update_sets_status() {
    let (_d, inv) = open().await;
    let store = inv.backlog();
    let (a, _) = store.suggest(&entry("alpha")).await.unwrap();
    let (b, _) = store.suggest(&entry("beta")).await.unwrap();

    let only_a = store.export(Some(&[a.id])).await.unwrap();
    assert_eq!(only_a.len(), 1);
    assert_eq!(only_a[0].status, BacklogStatus::Exported);

    let all = store.export(None).await.unwrap();
    assert_eq!(all.len(), 2, "exported rows can be exported again");
    assert!(all.iter().all(|e| e.status == BacklogStatus::Exported));

    let done = store
        .update(b.id, BacklogStatus::Done, Some("shipped in 0.4"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, BacklogStatus::Done);
    assert_eq!(done.note.as_deref(), Some("shipped in 0.4"));
    assert!(
        store
            .update(9999, BacklogStatus::Done, None)
            .await
            .unwrap()
            .is_none()
    );

    let remaining = store.export(None).await.unwrap();
    assert_eq!(remaining.len(), 1, "done rows leave the export set");
}

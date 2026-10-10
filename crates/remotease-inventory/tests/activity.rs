//! Activity notes: agent summaries are sanitised, link only the agent's
//! own jobs, and the audit reader hides its own polling.

use remotease_inventory::{Inventory, InventoryError};

async fn open() -> (tempfile::TempDir, Inventory) {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    (dir, inv)
}

async fn job(inv: &Inventory, actor: &str) -> i64 {
    sqlx::query(
        "INSERT INTO jobs (capability, state, actor, created_at, updated_at)
         VALUES ('clis.install', 'done', ?, 0, 0)",
    )
    .bind(actor)
    .execute(inv.pool())
    .await
    .unwrap()
    .last_insert_rowid()
}

async fn audit(inv: &Inventory, actor: &str, cap: &str) {
    sqlx::query(
        "INSERT INTO audit (ts, actor, capability, input_hash, outcome) VALUES (1, ?, ?, 'h', 'ok')",
    )
    .bind(actor)
    .bind(cap)
    .execute(inv.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn notes_link_only_the_agents_own_jobs() {
    let (_d, inv) = open().await;
    let mine = job(&inv, "agent:A").await;
    let theirs = job(&inv, "agent:B").await;
    let by_human = job(&inv, "human").await;

    let note = inv
        .activity()
        .add_note(
            "agent:A",
            "Installed codex on staging\u{1b}[2J",
            &[mine, theirs, by_human, 9999, mine],
            "done",
        )
        .await
        .unwrap();
    assert_eq!(note.job_ids, vec![mine]);
    assert_eq!(note.summary, "Installed codex on staging[2J");

    let listed = inv.activity().notes(10, Some("agent:A")).await.unwrap();
    assert_eq!(listed, vec![note]);
    assert!(
        inv.activity()
            .notes(10, Some("agent:B"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn rejects_empty_summary_and_unknown_outcome() {
    let (_d, inv) = open().await;
    for (summary, outcome) in [("  ", "done"), ("ok", "great")] {
        let err = inv
            .activity()
            .add_note("agent:A", summary, &[], outcome)
            .await
            .unwrap_err();
        assert!(matches!(err, InventoryError::InvalidEntry(_)), "{err}");
    }
}

#[tokio::test]
async fn calls_are_newest_first_filtered_and_skip_the_reader() {
    let (_d, inv) = open().await;
    audit(&inv, "agent:A", "vps.list").await;
    audit(&inv, "human", "audit.list").await;
    audit(&inv, "agent:A", "clis.install").await;
    audit(&inv, "human", "vps.list").await;

    let all = inv.activity().calls(10, None, "audit.list").await.unwrap();
    let caps: Vec<_> = all.iter().map(|c| c.capability.as_str()).collect();
    assert_eq!(caps, ["vps.list", "clis.install", "vps.list"]);

    let agent = inv
        .activity()
        .calls(10, Some("agent:A"), "audit.list")
        .await
        .unwrap();
    assert_eq!(agent.len(), 2);
    assert!(agent.iter().all(|c| c.actor == "agent:A"));
}

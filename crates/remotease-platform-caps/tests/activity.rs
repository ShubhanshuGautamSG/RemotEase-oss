//! `audit.note` / `audit.list` through the registry: notes are attributed
//! to the calling agent, the agent can't read the log, and the reader's
//! own polling stays out of it.

use std::sync::Arc;

use remotease_inventory::Inventory;
use remotease_registry::{Actor, CapabilityError, NoopJobs, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::json;
use tempfile::{TempDir, tempdir};

async fn registry() -> (TempDir, Registry, Inventory) {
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
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(NoopJobs));
    remotease_platform_caps::register_with_home(&registry, Some(dir.path().to_path_buf()));
    (dir, registry, inventory)
}

#[tokio::test]
async fn agent_note_is_attributed_and_listed_for_humans_only() {
    let (_d, reg, inv) = registry().await;
    let agent = Actor::Agent("01SESSION".to_string());
    let job = sqlx::query(
        "INSERT INTO jobs (capability, state, actor, created_at, updated_at)
         VALUES ('clis.install', 'done', 'agent:01SESSION', 0, 0)",
    )
    .execute(inv.pool())
    .await
    .unwrap()
    .last_insert_rowid();

    reg.invoke(agent.clone(), "backlog.list", json!({}))
        .await
        .unwrap();
    let out = reg
        .invoke(
            agent.clone(),
            "audit.note",
            json!({"summary": "Listed boxes and installed codex", "job_ids": [job], "outcome": "done"}),
        )
        .await
        .unwrap();
    assert_eq!(out["job_ids"], json!([job]));

    let err = reg
        .invoke(agent.clone(), "audit.list", json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::PermissionDenied(_)),
        "{err:?}"
    );
    assert!(reg.list(&agent).iter().all(|m| m.name != "audit.list"));

    reg.invoke(Actor::Human, "audit.list", json!({}))
        .await
        .unwrap();
    let log = reg
        .invoke(
            Actor::Human,
            "audit.list",
            json!({"actor": "agent:01SESSION"}),
        )
        .await
        .unwrap();
    assert_eq!(log["notes"][0]["actor"], json!("agent:01SESSION"));
    assert_eq!(
        log["notes"][0]["summary"],
        json!("Listed boxes and installed codex")
    );
    let caps: Vec<&str> = log["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["capability"].as_str().unwrap())
        .collect();
    // Newest first; the denied `audit.list` attempt is audited but hidden
    // like every other read of the log.
    assert_eq!(caps, ["audit.note", "backlog.list"]);
}

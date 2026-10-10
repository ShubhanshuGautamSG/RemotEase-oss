//! `backlog.*` through the registry: agents may suggest and read, only a
//! human may triage or export, and the export formats are stable.

use std::sync::Arc;

use remotease_inventory::Inventory;
use remotease_registry::{Actor, CapabilityError, NoopJobs, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

async fn registry() -> (TempDir, Registry) {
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
    let registry = Registry::new(inventory, secrets, Arc::new(NoopJobs));
    remotease_platform_caps::register_with_home(&registry, Some(dir.path().to_path_buf()));
    (dir, registry)
}

fn agent() -> Actor {
    Actor::Agent("01SESSION".to_string())
}

fn suggestion(title: &str) -> Value {
    json!({
        "title": title,
        "goal": "order a pizza for the team",
        "why_missing": "no food capability exists",
        "tried": ["vps.list"],
        "priority": "low"
    })
}

#[tokio::test]
async fn agent_can_suggest_and_list_but_not_triage_or_export() {
    let (_d, reg) = registry().await;

    let out = reg
        .invoke(agent(), "backlog.suggest", suggestion("Order pizza"))
        .await
        .unwrap();
    assert_eq!(out["created"], json!(true));
    let id = out["id"].as_i64().unwrap();

    let listed = reg
        .invoke(agent(), "backlog.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["entries"][0]["session"], json!("01SESSION"));

    for (name, input) in [
        ("backlog.update", json!({"id": id, "status": "done"})),
        ("backlog.export", json!({})),
    ] {
        let err = reg.invoke(agent(), name, input).await.unwrap_err();
        assert!(
            matches!(err, CapabilityError::PermissionDenied(_)),
            "{name} must be denied for agents, got {err:?}"
        );
        assert!(
            reg.list(&agent()).iter().all(|m| m.name != name),
            "{name} must not be offered to agents"
        );
    }
}

#[tokio::test]
async fn secrets_in_suggestions_are_refused() {
    let (_d, reg) = registry().await;
    let mut bad = suggestion("Use my key");
    bad["goal"] = json!("log in with key:01J8Z3Y2K9X4M5N6P7Q8R9S0TV");
    let err = reg
        .invoke(agent(), "backlog.suggest", bad)
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)), "{err:?}");
}

#[tokio::test]
async fn export_formats_are_stable_and_inert() {
    let (_d, reg) = registry().await;
    let mut e = suggestion("Order <b>pizza</b>");
    e["goal"] = json!("line one\n<script>alert(1)</script>");
    reg.invoke(agent(), "backlog.suggest", e).await.unwrap();

    let md = reg
        .invoke(Actor::Human, "backlog.export", json!({"format": "md"}))
        .await
        .unwrap();
    assert_eq!(md["count"], json!(1));
    let doc = md["document"].as_str().unwrap();
    assert!(doc.starts_with("# Remotease feature backlog"), "{doc}");
    assert!(!doc.contains("<script>") && !doc.contains("<b>"), "{doc}");
    assert!(doc.contains("**Goal**"));

    let js = reg
        .invoke(Actor::Human, "backlog.export", json!({"format": "json"}))
        .await
        .unwrap();
    let parsed: Value = serde_json::from_str(js["document"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["schema"], json!("remotease.backlog/1"));
    assert_eq!(parsed["entries"][0]["status"], json!("exported"));

    let done = reg
        .invoke(
            Actor::Human,
            "backlog.update",
            json!({"id": parsed["entries"][0]["id"], "status": "done", "note": "shipped"}),
        )
        .await
        .unwrap();
    assert_eq!(done["entry"]["status"], json!("done"));
}

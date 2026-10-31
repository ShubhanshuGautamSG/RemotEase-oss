use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, NoopJobs,
    Registry,
};
use remotease_secrets::{SecretStore, SecretString};
use serde_json::{Value, json};

struct Echo;

#[async_trait]
impl Capability for Echo {
    fn name(&self) -> &str {
        "echo"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "x": true },
                "required": ["x"]
            }),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        Ok(input)
    }
}

struct HumanOnly;

#[async_trait]
impl Capability for HumanOnly {
    fn name(&self) -> &str {
        "admin.only"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!(true),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            human_only: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({"ok": true}))
    }
}

async fn services(dir: &Path) -> (Registry, Inventory) {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let dir = dir.to_path_buf();
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    let registry = Registry::new(inventory.clone(), Arc::new(secrets), Arc::new(NoopJobs));
    (registry, inventory)
}

#[tokio::test]
async fn invoke_returns_output_for_human_and_agent() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, _inv) = services(dir.path()).await;
    reg.register(Arc::new(Echo));

    let out = reg
        .invoke(Actor::Human, "echo", json!({"x": 1}))
        .await
        .unwrap();
    assert_eq!(out, json!({"x": 1}));

    let out = reg
        .invoke(Actor::Agent("sess-1".to_string()), "echo", json!({"x": 2}))
        .await
        .unwrap();
    assert_eq!(out, json!({"x": 2}));
}

#[tokio::test]
async fn agent_cannot_invoke_human_only() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, _inv) = services(dir.path()).await;
    reg.register(Arc::new(HumanOnly));

    let err = reg
        .invoke(Actor::Agent("sess-1".to_string()), "admin.only", json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::PermissionDenied(_)),
        "expected PermissionDenied, got {err:?}"
    );

    // The same call as a human succeeds.
    reg.invoke(Actor::Human, "admin.only", json!({}))
        .await
        .unwrap();
}

#[tokio::test]
async fn schema_invalid_input_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, _inv) = services(dir.path()).await;
    reg.register(Arc::new(Echo));

    let err = reg
        .invoke(Actor::Human, "echo", json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "expected InvalidInput, got {err:?}"
    );
}

#[tokio::test]
async fn unknown_capability_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, _inv) = services(dir.path()).await;

    let err = reg
        .invoke(Actor::Human, "nope", json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::NotFound(_)),
        "expected NotFound, got {err:?}"
    );
}

#[tokio::test]
async fn list_hides_human_only_from_agents() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, _inv) = services(dir.path()).await;
    reg.register(Arc::new(Echo));
    reg.register(Arc::new(HumanOnly));

    let human: Vec<String> = reg
        .list(&Actor::Human)
        .iter()
        .map(|m| m.name.clone())
        .collect();
    assert_eq!(human, vec!["admin.only", "echo"]);

    let agent: Vec<String> = reg
        .list(&Actor::Agent("sess-1".to_string()))
        .iter()
        .map(|m| m.name.clone())
        .collect();
    assert_eq!(agent, vec!["echo"]);
}

#[tokio::test]
async fn every_invoke_writes_one_audit_row_with_hashed_input() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    reg.register(Arc::new(Echo));
    reg.register(Arc::new(HumanOnly));

    let sentinel = "hunter2-secret-sentinel";
    reg.invoke(Actor::Human, "echo", json!({"x": sentinel}))
        .await
        .unwrap();
    reg.invoke(Actor::Agent("s1".to_string()), "echo", json!({"x": 1}))
        .await
        .unwrap();
    // Failed invokes are audited too — denied/invalid attempts are exactly
    // what an audit trail exists for.
    let _ = reg
        .invoke(Actor::Agent("s1".to_string()), "admin.only", json!({}))
        .await;
    let _ = reg.invoke(Actor::Human, "echo", json!({})).await;
    let _ = reg.invoke(Actor::Human, "missing", json!({})).await;

    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT actor, capability, input_hash, outcome FROM audit ORDER BY id")
            .fetch_all(inv.pool())
            .await
            .unwrap();

    // Exactly one row per invoke.
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].0, "human");
    assert_eq!(rows[0].1, "echo");
    assert_eq!(rows[0].3, "ok");
    assert_eq!(rows[1].0, "agent:s1");
    assert_eq!(rows[1].3, "ok");
    assert!(
        rows[2].3.starts_with("error:"),
        "denied call outcome: {}",
        rows[2].3
    );
    assert!(
        rows[3].3.starts_with("error:"),
        "invalid input outcome: {}",
        rows[3].3
    );
    assert!(
        rows[4].3.starts_with("error:"),
        "unknown cap outcome: {}",
        rows[4].3
    );

    // input_hash is a SHA-256 hex digest — never the raw input.
    for (_, _, hash, _) in &rows {
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }
    assert_ne!(rows[0].2, format!("{{\"x\":\"{sentinel}\"}}"));

    // No input material anywhere in the audit table.
    for (actor, capability, input_hash, outcome) in &rows {
        for col in [actor, capability, input_hash, outcome] {
            assert!(
                !col.contains(sentinel),
                "audit column leaked input material: {col}"
            );
        }
    }
}

/// A capability whose name is owned, not a `'static` literal — the shape a
/// plugin capability needs so it can stop `Box::leak`-ing a fresh
/// allocation every time it's (re)activated. Does not compile under the
/// current `Capability::name(&self) -> &'static str`.
struct OwnedName(String);

#[async_trait]
impl Capability for OwnedName {
    fn name(&self) -> &str {
        &self.0
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!(true),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({"ok": true}))
    }
}

#[tokio::test]
async fn owned_capability_name() {
    let cap = OwnedName("plugin.dynamic.one".to_string());
    assert_eq!(cap.name(), "plugin.dynamic.one");
}

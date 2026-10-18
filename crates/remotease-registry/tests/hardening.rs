//! The registry is the one gate every caller passes through (UI, MCP agent,
//! Wasm host function), so a misbehaving capability or a misbehaving agent
//! must not be able to dodge the audit trail or grow it without bound.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, NoopJobs,
    RateLimiter, Registry,
};
use remotease_secrets::{SecretStore, SecretString};
use serde_json::{Value, json};

struct Panics;

#[async_trait]
impl Capability for Panics {
    fn name(&self) -> &'static str {
        "test.panics"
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
        panic!("capability bug");
    }
}

struct Ok1;

#[async_trait]
impl Capability for Ok1 {
    fn name(&self) -> &'static str {
        "test.ok"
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

async fn audit_rows(inv: &Inventory) -> Vec<(String, String, String)> {
    sqlx::query_as("SELECT actor, capability, outcome FROM audit ORDER BY id")
        .fetch_all(inv.pool())
        .await
        .unwrap()
}

/// A capability that panics must come back as an error to the caller (not
/// unwind through the web handler or MCP session) and still leave its audit
/// row: "exactly one row per invoke" has no panic exception.
#[tokio::test]
async fn a_panicking_capability_is_an_internal_error_and_is_audited() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    reg.register(Arc::new(Panics));
    reg.register(Arc::new(Ok1));

    let err = reg
        .invoke(Actor::Agent("s1".into()), "test.panics", json!({}))
        .await
        .expect_err("a panic must surface as an error");
    assert_eq!(err.code(), "internal", "{err}");

    let rows = audit_rows(&inv).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1, "test.panics");
    assert_eq!(rows[0].2, "error:internal");

    // The registry keeps serving afterwards.
    assert_eq!(
        reg.invoke(Actor::Human, "test.ok", json!({}))
            .await
            .unwrap(),
        json!({"ok": true})
    );
}

/// An agent can send any string as a tool name. The audit table must not
/// store megabytes of it per call.
#[tokio::test]
async fn an_enormous_unknown_capability_name_is_truncated_in_the_audit_log() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    let name = "x".repeat(1_000_000);
    let err = reg
        .invoke(Actor::Agent("s1".into()), &name, json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "not_found");
    let rows = audit_rows(&inv).await;
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].1.chars().count() <= 256,
        "audit stored a {}-char capability name",
        rows[0].1.chars().count()
    );
    assert!(rows[0].1.starts_with("xxxx"));
}

/// A runaway agent calling made-up tool names bypassed the limiter (which
/// only keys real capabilities), writing an audit row per call without
/// bound. Unknown names now share one bucket per actor.
#[tokio::test]
async fn unknown_capability_floods_are_rate_limited_per_actor() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, _inv) = services(dir.path()).await;
    let reg = reg.with_rate_limit(Some(RateLimiter::new(0.001, 3)));
    reg.register(Arc::new(Ok1));
    let agent = || Actor::Agent("runaway".into());

    let mut limited = 0;
    for i in 0..10 {
        match reg
            .invoke(agent(), &format!("made.up.{i}"), json!({}))
            .await
        {
            Err(CapabilityError::RateLimited { .. }) => limited += 1,
            Err(CapabilityError::NotFound(_)) => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert_eq!(limited, 7, "burst of 3, then limited");

    // Other actors, and real capabilities, are unaffected.
    assert!(matches!(
        reg.invoke(Actor::Human, "made.up.0", json!({})).await,
        Err(CapabilityError::NotFound(_))
    ));
    reg.invoke(agent(), "test.ok", json!({})).await.unwrap();
}

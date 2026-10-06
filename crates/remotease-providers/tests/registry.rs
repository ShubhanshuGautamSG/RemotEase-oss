//! Tests for the provider adapter registry, error hygiene, and the
//! scripted `MockAdapter` used by cap/job tests in sibling crates.

use std::sync::Arc;

use remotease_providers::mock::MockAdapter;
use remotease_providers::{
    AdapterRegistry, CreateSpec, CreatedServer, HttpClient, LinkedToken, ProviderAdapter,
    ProviderError, ServerStatus,
};

#[test]
fn registry_lists_adapters() {
    let registry = AdapterRegistry::new();
    let metas = registry.list();
    assert!(!metas.is_empty(), "registry ships at least one adapter");
    let stub = metas.iter().find(|m| m.id == "stub").expect("stub adapter");
    assert!(!stub.name.is_empty());
}

#[test]
fn registry_get_returns_object_safe_adapter() {
    let registry = AdapterRegistry::new();
    let adapter: Arc<dyn ProviderAdapter> = registry.get("stub").expect("stub adapter registered");
    assert_eq!(adapter.id(), "stub");
    assert!(!adapter.name().is_empty());
    assert!(registry.get("no-such-provider").is_none());
}

#[test]
fn error_display_is_bounded_and_token_free() {
    let planted = "dop_v1_supersecrettoken";
    let body = format!("{}{}", "x".repeat(4096), planted);
    let shown = ProviderError::api(500, &body).to_string();
    assert!(!shown.contains(planted), "display leaked token: {shown}");
    assert!(
        shown.len() < 400,
        "unbounded display: {} chars",
        shown.len()
    );

    for err in [
        ProviderError::unauthorized("bad credential"),
        ProviderError::NotFound,
        ProviderError::RateLimited,
        ProviderError::transport("connection reset"),
    ] {
        let shown = err.to_string();
        assert!(!shown.contains(planted), "{shown}");
        assert!(shown.len() < 400);
    }
}

#[test]
fn linked_token_debug_never_prints_material() {
    let token = LinkedToken::new("dop_v1_supersecrettoken".to_owned());
    let shown = format!("{token:?}");
    assert!(!shown.contains("dop_v1_supersecrettoken"), "{shown}");
}

#[tokio::test]
async fn mock_adapter_serves_queued_responses() {
    let adapter = MockAdapter::new("mock");
    adapter.push_create(Ok(CreatedServer {
        server_id: "srv-1".to_owned(),
        ip: None,
    }));
    adapter.push_status(Ok(ServerStatus::Pending));
    adapter.push_status(Ok(ServerStatus::Active {
        ip: "1.2.3.4".to_owned(),
    }));

    let http = HttpClient::new();
    let token = LinkedToken::new("t".to_owned());
    let spec = CreateSpec {
        plan_id: "p".to_owned(),
        region: "r".to_owned(),
        name: "n".to_owned(),
        ssh_pubkey: "ssh-ed25519 AAAA".to_owned(),
    };

    let created = adapter.create(&http, &token, &spec).await.unwrap();
    assert_eq!(created.server_id, "srv-1");

    assert!(matches!(
        adapter.status(&http, &token, "srv-1").await.unwrap(),
        ServerStatus::Pending
    ));
    match adapter.status(&http, &token, "srv-1").await.unwrap() {
        ServerStatus::Active { ip } => assert_eq!(ip, "1.2.3.4"),
        other => panic!("expected active, got {other:?}"),
    }

    // Unscripted call fails loudly naming the method.
    let err = adapter.delete(&http, &token, "srv-1").await.unwrap_err();
    assert!(err.to_string().contains("delete"), "{err}");

    // The call ledger lets job tests assert ordering (e.g. create fired once
    // after the approval gate).
    let calls = adapter.calls();
    assert!(calls.iter().any(|c| c.starts_with("create")), "{calls:?}");
    assert_eq!(calls.iter().filter(|c| c.starts_with("status")).count(), 2);
}

#[test]
fn registry_with_adapters_replaces_default_set() {
    let mock: Arc<dyn ProviderAdapter> = Arc::new(MockAdapter::new("custom-mock"));
    let registry = AdapterRegistry::with_adapters(vec![mock]);
    assert!(registry.get("custom-mock").is_some());
    assert!(registry.get("stub").is_none());
    assert_eq!(registry.list().len(), 1);
}

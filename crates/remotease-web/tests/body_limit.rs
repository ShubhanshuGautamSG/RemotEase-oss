//! Global request-body cap: `RequestBodyLimitLayer` bounds every POST
//! body at 1 MiB — no route today legitimately takes more, so an
//! oversized body is 413 whether or not the request is authenticated
//! (the cap refuses it before auth work happens at all).

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, Registry,
};
use remotease_secrets::{SecretStore, SecretString};
use remotease_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "test-session-token";

struct Echo;

#[async_trait]
impl Capability for Echo {
    fn name(&self) -> &'static str {
        "echo"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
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

async fn services(dir: &Path) -> AppState {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let secrets_dir = dir.join("secrets");
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&secrets_dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    let secrets = Arc::new(secrets);
    let jobs = Jobs::new(inventory.clone(), secrets.clone(), dir.join("job-logs"));
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    registry.register(Arc::new(Echo));
    AppState::new(registry, jobs, TOKEN.to_string())
}

#[tokio::test]
async fn oversized_capability_body_is_413() {
    let dir = tempfile::tempdir().unwrap();
    let app = remotease_web::router(services(dir.path()).await);

    let big = json!({"input": {"blob": "x".repeat(2 * 1024 * 1024)}}).to_string();
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cap/echo")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(big))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn oversized_body_is_413_before_auth() {
    let dir = tempfile::tempdir().unwrap();
    let app = remotease_web::router(services(dir.path()).await);

    // No bearer at all: with a declared Content-Length over the cap the
    // layer refuses the request before routing/auth — a junk payload
    // should never reach the auth middleware.
    let big = "x".repeat(2 * 1024 * 1024);
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cap/echo")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, big.len())
                .body(Body::from(big))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn normal_sized_body_still_invokes() {
    let dir = tempfile::tempdir().unwrap();
    let app = remotease_web::router(services(dir.path()).await);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cap/echo")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"input": {"ok": true}}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

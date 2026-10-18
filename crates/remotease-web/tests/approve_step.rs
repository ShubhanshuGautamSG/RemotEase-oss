//! `POST /api/jobs/{id}/approve` can name the gate the approver was looking
//! at. A job that has moved on to another destructive step is refused with
//! 409 `gate_moved` instead of the new gate being waved through.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use remotease_inventory::Inventory;
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_registry::{Actor, CallCtx, CapabilityError, JobHandler, JobMeta, JobRun, Registry};
use remotease_secrets::{SecretStore, SecretString};
use remotease_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "approve-step-token";

struct TwoGates;

#[async_trait]
impl JobHandler for TwoGates {
    fn destructive_steps(&self) -> Vec<String> {
        vec!["lockout".to_owned(), "wipe".to_owned()]
    }

    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.checkpoint("lockout").await?;
        job.checkpoint("wipe").await?;
        Ok(json!({"done": true}))
    }
}

async fn rig(dir: &std::path::Path) -> (Router, Jobs) {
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
    let registry = Registry::new(inventory, secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    (
        remotease_web::router(AppState::new(registry, jobs.clone(), TOKEN.to_owned())),
        jobs,
    )
}

async fn approve(app: &Router, id: i64, body: Value) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::post(format!("/api/jobs/{id}/approve"))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn parked_at(jobs: &Jobs, id: JobId, step: &str) {
    for _ in 0..200 {
        if matches!(
            jobs.get(id).await.unwrap().state,
            JobState::AwaitingApproval { step: ref s } if s == step
        ) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("job never parked at {step}");
}

#[tokio::test]
async fn an_approval_names_its_gate_and_cannot_release_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let (app, jobs) = rig(dir.path()).await;
    let meta = JobMeta {
        capability: "test.two_gates".into(),
        input_hash: "x".into(),
        actor: Actor::Human,
        requires_approval: true,
    };
    let id = jobs.submit(Arc::new(TwoGates), meta).await.unwrap();
    parked_at(&jobs, id, "lockout").await;

    // The wrong step is refused and changes nothing.
    let (status, body) = approve(&app, id.0, json!({"step": "wipe"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "gate_moved");
    assert!(
        body["message"].as_str().unwrap().contains("'lockout'"),
        "{body}"
    );
    assert!(matches!(
        jobs.get(id).await.unwrap().state,
        JobState::AwaitingApproval { ref step } if step == "lockout"
    ));

    // The right step releases exactly that gate…
    let (status, body) = approve(&app, id.0, json!({"step": "lockout"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    parked_at(&jobs, id, "wipe").await;

    // …and a second click on the same (now stale) gate cannot release `wipe`.
    let (status, body) = approve(&app, id.0, json!({"step": "lockout"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "gate_moved");
    parked_at(&jobs, id, "wipe").await;

    // A step-less approval (older clients) still means "whatever is parked now".
    let (status, _) = approve(&app, id.0, json!({})).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn malformed_approve_bodies_are_400_not_500() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _jobs) = rig(dir.path()).await;
    for raw in [r#"{"step": 7}"#, r#"{"assertion": "nope"}"#, "[", "null"] {
        let res = app
            .clone()
            .oneshot(
                Request::post("/api/jobs/1/approve")
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                    .body(Body::from(raw))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(res.status().is_client_error(), "{raw}: {}", res.status());
    }
}

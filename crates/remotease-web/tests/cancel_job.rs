//! `POST /api/jobs/{id}/cancel` stops a job cooperatively and is refused
//! once the job has already reached a terminal state.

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

const TOKEN: &str = "cancel-job-token";

struct OneGate;

#[async_trait]
impl JobHandler for OneGate {
    fn destructive_steps(&self) -> Vec<String> {
        vec!["lockout".to_owned()]
    }

    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.checkpoint("lockout").await?;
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

async fn cancel(app: &Router, id: i64) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::post(format!("/api/jobs/{id}/cancel"))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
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

async fn wait_cancelled(jobs: &Jobs, id: JobId) {
    for _ in 0..200 {
        if matches!(jobs.get(id).await.unwrap().state, JobState::Cancelled) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("job never reached cancelled");
}

#[tokio::test]
async fn cancel_route_stops_a_parked_job_and_refuses_a_second_call() {
    let dir = tempfile::tempdir().unwrap();
    let (app, jobs) = rig(dir.path()).await;
    let meta = JobMeta {
        capability: "test.one_gate".into(),
        input_hash: "x".into(),
        actor: Actor::Human,
        requires_approval: true,
    };
    let id = jobs.submit(Arc::new(OneGate), meta).await.unwrap();
    parked_at(&jobs, id, "lockout").await;

    let (status, body) = cancel(&app, id.0).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);

    wait_cancelled(&jobs, id).await;

    let (status, body) = cancel(&app, id.0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "conflict");
}

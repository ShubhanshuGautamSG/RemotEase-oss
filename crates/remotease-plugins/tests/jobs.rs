//! Durable jobs across the plugin boundary.
//!
//! `hello-guest` is compiled for `wasm32-wasip1` on demand via
//! `cargo build --target wasm32-wasip1`; tests skip gracefully when the
//! target is absent (the environment blueprint provides it, so a skip on a
//! provisioned machine is a red flag).
//!
//! The covered flow: a guest calls `job_submit` for its own
//! `test.slow` capability (`long_running` + `destructive`,
//! `gated_steps: ["gate"]`) → the job parks `awaiting` at `gate` →
//! `approve` resumes inside the *same* wasm invoke → `done`, with guest
//! log lines on the durable job log. Dropping every `Jobs` handle
//! mid-`awaiting` interrupts the job the same way a process crash does;
//! `resume_pending` + a re-invocation completes it.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use remotease_inventory::Inventory;
use remotease_jobs::{JobId, JobState, JobStore, Jobs};
use remotease_plugins::{GuestCtx, GuestServices, PlatformServices, PluginHandle, PluginHost};
use remotease_registry::{Actor, Registry};
use remotease_secrets::{SecretStore, SecretString};
use serde_json::json;
use tempfile::{TempDir, tempdir};

/// Build the fixture guest for wasm32-wasip1 and return its .wasm path.
/// `None` (with an eprintln) when the target or build is unavailable.
fn build_guest() -> Option<PathBuf> {
    let example = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/hello-guest");
    let target_dir = example.join("target");
    let artifact = target_dir
        .join("wasm32-wasip1")
        .join("debug")
        .join("hello_guest.wasm");

    let status = Command::new(env!("CARGO"))
        .arg("build")
        .arg("--manifest-path")
        .arg(example.join("Cargo.toml"))
        .arg("--target")
        .arg("wasm32-wasip1")
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--locked")
        .status()
        .ok()?;
    if !status.success() || !artifact.exists() {
        eprintln!("skipping: wasm32-wasip1 guest build unavailable");
        return None;
    }
    Some(artifact)
}

struct Rig {
    dir: TempDir,
    inventory: Inventory,
    secrets: Arc<SecretStore>,
    registry: Registry,
    jobs: Jobs,
    host: Arc<PluginHost>,
    handle: PluginHandle,
    services: Arc<PlatformServices>,
}

/// Full stack: real inventory, secrets, registry, durable runner, wasm
/// host, and the plugin's `PlatformServices` wired to a *detached* jobs
/// handle — a guarded handle inside services would keep the runner alive
/// and break the drop-handles restart test.
async fn rig() -> Option<Rig> {
    let wasm = build_guest()?;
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
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        dir.path().join("job-logs"),
    );
    let registry = Registry::new(
        inventory.clone(),
        secrets.clone(),
        Arc::new(jobs.detached()),
    );
    jobs.attach_registry(registry.clone());
    let host = Arc::new(PluginHost::new().expect("PluginHost::new"));
    let handle = host.load(&wasm).await.expect("load hello-guest");
    let services = Arc::new(PlatformServices::new(
        registry.clone(),
        inventory.clone(),
        handle.manifest.clone(),
        host.clone(),
        Arc::new(jobs.detached()),
    ));
    Some(Rig {
        dir,
        inventory,
        secrets,
        registry,
        jobs,
        host,
        handle,
        services,
    })
}

async fn wait_for(jobs: &Jobs, id: JobId, pred: impl Fn(&JobState) -> bool) -> JobState {
    for _ in 0..3000 {
        let rec = jobs.get(id).await.unwrap();
        if pred(&rec.state) {
            return rec.state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job {} did not reach expected state", id.0);
}

/// Poll a job row through the store directly — works while every `Jobs`
/// handle is dropped (the restart simulation).
async fn wait_for_row(store: &JobStore, id: JobId, pred: impl Fn(&JobState) -> bool) -> JobState {
    for _ in 0..3000 {
        let rec = store.get(id).await.unwrap();
        if pred(&rec.state) {
            return rec.state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job {} did not reach expected state", id.0);
}

async fn job_log(rig: &Rig, id: JobId) -> String {
    let rec = rig.jobs.get(id).await.unwrap();
    tokio::fs::read_to_string(
        rig.dir
            .path()
            .join("job-logs")
            .join(rec.log_ref.expect("log_ref set once the job logged")),
    )
    .await
    .unwrap()
}

/// The guest-facing view of `rig.services` under a given actor.
fn bound(rig: &Rig, actor: Actor) -> Arc<PlatformServices> {
    rig.services.bind(actor, None)
}

#[tokio::test]
async fn plugin_job_gates_approves_and_completes() {
    let Some(rig) = rig().await else {
        return;
    };

    // The guest itself submits the job: `test.submit` calls the
    // `job_submit` host fn for `test.slow` with requires_approval.
    let out = rig
        .host
        .invoke(
            "hello",
            "test.submit",
            json!({}),
            GuestCtx {
                services: bound(&rig, Actor::Agent("test".to_string())),
                in_job: false,
            },
        )
        .await
        .expect("test.submit");
    let id = JobId(out["job_id"].as_i64().expect("job id"));

    // The job parks at the manifest-declared gate inside the same wasm
    // invoke — the host fn suspends rather than failing the call.
    let state = wait_for(&rig.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "gate".to_string()
        }
    );

    // The row is attributed to the capability and the *caller's* actor —
    // the plugin is never an identity.
    let rec = rig.jobs.get(id).await.unwrap();
    assert_eq!(rec.capability, "test.slow");
    assert_eq!(rec.actor, Actor::Agent("test".to_string()));
    assert!(rec.requires_approval);

    rig.jobs.approve(id).await.unwrap();
    let state = wait_for(&rig.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // The invoke's return value lands in the job result slot, and the
    // guest's `log` lines rode the durable job log — including the line
    // emitted after the approval resumed the suspended invoke.
    assert_eq!(
        rig.jobs.result(id).await.unwrap(),
        Some(json!({ "slow": true }))
    );
    let log = job_log(&rig, id).await;
    assert!(log.contains("slow:before gate"), "log: {log}");
    assert!(log.contains("slow:after gate"), "log: {log}");
}

#[tokio::test]
async fn plugin_job_interrupted_on_restart_resumes_by_reinvoke() {
    let Some(rig) = rig().await else {
        return;
    };
    let store = JobStore::new(rig.inventory.pool().clone());

    let out = rig
        .host
        .invoke(
            "hello",
            "test.submit",
            json!({}),
            GuestCtx {
                services: bound(&rig, Actor::Human),
                in_job: false,
            },
        )
        .await
        .expect("test.submit");
    let id = JobId(out["job_id"].as_i64().expect("job id"));
    wait_for(&rig.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;

    // Simulate a process stop: the last guarded `Jobs` handle drops while
    // the guest invoke is parked at the gate. The checkpoint unwinds and
    // the row lands `interrupted`, checkpoint retained — never `failed`.
    drop(rig.jobs);
    let state = wait_for_row(&store, id, |s| matches!(s, JobState::Interrupted)).await;
    assert_eq!(state, JobState::Interrupted);
    assert_eq!(
        store.get(id).await.unwrap().checkpoint.as_deref(),
        Some("gate")
    );

    // Boot-time recovery on the same DB: nothing left in-flight.
    let jobs2 = Jobs::new(
        rig.inventory.clone(),
        rig.secrets.clone(),
        rig.dir.path().join("job-logs"),
    );
    jobs2.attach_registry(rig.registry.clone());
    jobs2.resume_pending().await.unwrap();
    assert_eq!(store.get(id).await.unwrap().state, JobState::Interrupted);

    // Re-invocation submits a fresh handler for the same capability; the
    // guest runs again, re-gates, and completes on approval.
    let services2 = Arc::new(PlatformServices::new(
        rig.registry.clone(),
        rig.inventory.clone(),
        rig.handle.manifest.clone(),
        rig.host.clone(),
        Arc::new(jobs2.detached()),
    ));
    let id2 = JobId(
        services2
            .bind(Actor::Human, None)
            .job_submit("hello", "test.slow", json!({}), true)
            .await
            .expect("re-submit test.slow"),
    );
    let state = wait_for(&jobs2, id2, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "gate".to_string()
        }
    );
    jobs2.approve(id2).await.unwrap();
    let state = wait_for(&jobs2, id2, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
}

#[tokio::test]
async fn job_checkpoint_on_non_job_invoke_errors() {
    let Some(rig) = rig().await else {
        return;
    };
    let err = rig
        .host
        .invoke(
            "hello",
            "test.checkpoint",
            json!({}),
            GuestCtx {
                services: bound(&rig, Actor::Human),
                in_job: false,
            },
        )
        .await
        .expect_err("checkpoint outside a job must error, not panic");
    assert_eq!(err.code(), "internal");
}

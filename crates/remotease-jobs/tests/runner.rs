//! Task 6 acceptance: durable, checkpointed, approval-gated job runner.
//!
//! - `requires_approval` job pauses at the handler's destructive checkpoint,
//!   completes only after `approve`.
//! - `requires_approval=false` job runs to `Done` through the same checkpoint.
//! - Reopening the store (process restart) + `resume_pending` leaves no
//!   `queued`/`running`/`awaiting` rows: in-flight jobs become `interrupted`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_jobs::{JobError, JobId, JobState, JobStore, Jobs};
use remotease_registry::{Actor, CallCtx, CapabilityError, JobHandler, JobMeta, JobRun, Registry};
use remotease_secrets::{SecretStore, SecretString};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::sync::Notify;

fn meta(requires_approval: bool) -> JobMeta {
    JobMeta {
        capability: "test.cap".to_string(),
        input_hash: "deadbeef".to_string(),
        actor: Actor::Human,
        requires_approval,
    }
}

struct Harness {
    jobs: Jobs,
    dir: TempDir,
    _registry: Registry,
    inventory: Inventory,
}

async fn harness() -> Harness {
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
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    Harness {
        jobs,
        dir,
        _registry: registry,
        inventory,
    }
}

/// Logs before and after a `lockout` checkpoint — the destructive step a
/// handler gates behind human approval.
struct GateHandler;

#[async_trait]
impl JobHandler for GateHandler {
    fn destructive_steps(&self) -> Vec<String> {
        vec!["lockout".to_string()]
    }

    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.log("starting").await?;
        job.checkpoint("lockout").await?;
        job.log("resumed").await?;
        Ok(json!({ "result": "ok" }))
    }
}

/// Checkpoints at a non-destructive step before the gated one — the
/// `gather` checkpoint must record progress without pausing.
struct ProgressHandler;

#[async_trait]
impl JobHandler for ProgressHandler {
    fn destructive_steps(&self) -> Vec<String> {
        vec!["lockout".to_string()]
    }

    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.checkpoint("gather").await?;
        job.checkpoint("lockout").await?;
        Ok(json!({ "result": "ok" }))
    }
}

/// No destructive steps: even under `requires_approval` its checkpoints
/// only record progress, so the job runs straight through.
struct RecordOnlyHandler;

#[async_trait]
impl JobHandler for RecordOnlyHandler {
    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.checkpoint("gather").await?;
        job.log("finished").await?;
        Ok(json!({ "result": "ok" }))
    }
}

/// Errors only when the test releases it — a genuine handler failure whose
/// timing can be placed exactly at runner teardown.
struct ControlledFailHandler {
    gate: Arc<Notify>,
}

#[async_trait]
impl JobHandler for ControlledFailHandler {
    async fn run(&self, _ctx: &CallCtx, _job: &dyn JobRun) -> Result<Value, CapabilityError> {
        self.gate.notified().await;
        Err(CapabilityError::Internal("disk full".to_string()))
    }
}

/// Checkpoints "step1", waits on a test-controlled gate, then checkpoints
/// "step2" — lets a test cancel the job while it's parked between steps.
struct SlowHandler {
    gate: Arc<Notify>,
}

#[async_trait]
impl JobHandler for SlowHandler {
    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.checkpoint("step1").await?;
        self.gate.notified().await;
        job.checkpoint("step2").await?;
        Ok(json!({ "result": "ok" }))
    }
}

/// Gated steps read from runtime data — a recipe-driven handler (Task 9)
/// learns which steps are destructive from YAML, not 'static names.
struct RecipeLikeHandler {
    gated: Vec<String>,
    step: String,
}

#[async_trait]
impl JobHandler for RecipeLikeHandler {
    fn destructive_steps(&self) -> Vec<String> {
        self.gated.clone()
    }

    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.checkpoint("setup").await?;
        job.checkpoint(&self.step.clone()).await?;
        Ok(json!({ "result": "ok" }))
    }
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

#[tokio::test]
async fn gated_job_pauses_at_checkpoint_and_completes_on_approve() {
    let h = harness().await;
    let id = h
        .jobs
        .submit(Arc::new(GateHandler), meta(true))
        .await
        .unwrap();

    let state = wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "lockout".to_string()
        }
    );

    // Only the gate releases it: approving a non-awaiting job errors.
    assert!(h.jobs.approve(JobId(999)).await.is_err());

    h.jobs.approve(id).await.unwrap();
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let rec = h.jobs.get(id).await.unwrap();
    let log = tokio::fs::read_to_string(
        h.dir
            .path()
            .join("job-logs")
            .join(rec.log_ref.expect("log_ref set once the job logged")),
    )
    .await
    .unwrap();
    assert!(log.contains("starting"));
    assert!(log.contains("resumed"));
}

#[tokio::test]
async fn ungated_job_runs_to_done_without_pausing() {
    let h = harness().await;
    // Fresh DB: first job id is 1 — subscribe before submit so no events are missed.
    let mut rx = h.jobs.stream(JobId(1));

    let id = h
        .jobs
        .submit(Arc::new(GateHandler), meta(false))
        .await
        .unwrap();
    assert_eq!(id, JobId(1));

    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // The same "lockout" checkpoint did not pause this job: the pause requires
    // `requires_approval`, and the stream carried logs + state changes.
    let mut saw_start = false;
    let mut saw_resume = false;
    let mut saw_done = false;
    // The DB reaches Done before the broadcast tail is delivered, so wait for
    // the events instead of draining what happens to be queued right now.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !(saw_start && saw_resume && saw_done) {
        let Ok(Ok(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await else {
            break;
        };
        match ev {
            remotease_jobs::JobEvent::Log { line } => {
                saw_start |= line == "starting";
                saw_resume |= line == "resumed";
            }
            remotease_jobs::JobEvent::State {
                state: JobState::Done,
            } => saw_done = true,
            _ => {}
        }
    }
    assert!(saw_start && saw_resume && saw_done);
}

#[tokio::test]
async fn resume_pending_marks_inflight_jobs_interrupted() {
    // Simulate rows persisted by a previous runner instance before a crash:
    // a fresh `Jobs` on the same DB must leave no in-flight states behind.
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let store = JobStore::new(inventory.pool().clone());

    let queued = store.insert(&meta(false), None).await.unwrap();
    let running = store.insert(&meta(false), None).await.unwrap();
    store.set_state(running, &JobState::Running).await.unwrap();
    let awaiting = store.insert(&meta(true), None).await.unwrap();
    store
        .set_state(
            awaiting,
            &JobState::AwaitingApproval {
                step: "lockout".to_string(),
            },
        )
        .await
        .unwrap();
    let done = store.insert(&meta(false), None).await.unwrap();
    store.set_state(done, &JobState::Done).await.unwrap();

    let secrets = Arc::new(
        SecretStore::open(
            &dir.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let jobs = Jobs::new(inventory.clone(), secrets, dir.path().join("job-logs"));
    jobs.resume_pending().await.unwrap();

    let rows = store.list().await.unwrap();
    assert!(
        rows.iter().all(|r| !matches!(
            r.state,
            JobState::Queued | JobState::Running | JobState::AwaitingApproval { .. }
        )),
        "no queued/running/awaiting rows may remain after resume_pending"
    );

    assert_eq!(jobs.get(queued).await.unwrap().state, JobState::Interrupted);
    assert_eq!(
        jobs.get(running).await.unwrap().state,
        JobState::Interrupted
    );
    assert_eq!(
        jobs.get(awaiting).await.unwrap().state,
        JobState::Interrupted
    );
    // The retained checkpoint names where the job can resume from.
    assert_eq!(
        jobs.get(awaiting).await.unwrap().checkpoint.as_deref(),
        Some("lockout")
    );
    assert_eq!(jobs.get(done).await.unwrap().state, JobState::Done);
}

#[tokio::test]
async fn approval_gate_only_pauses_on_destructive_steps() {
    let h = harness().await;
    let id = h
        .jobs
        .submit(Arc::new(ProgressHandler), meta(true))
        .await
        .unwrap();

    // `gather` is not in `destructive_steps`: the job must pass it without
    // pausing and park only at `lockout`.
    let state = wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "lockout".to_string()
        }
    );

    h.jobs.approve(id).await.unwrap();
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
}

#[tokio::test]
async fn approval_job_without_destructive_steps_runs_to_done() {
    let h = harness().await;
    let id = h
        .jobs
        .submit(Arc::new(RecordOnlyHandler), meta(true))
        .await
        .unwrap();

    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    // The non-destructive checkpoint was still recorded durably.
    let rec = h.jobs.get(id).await.unwrap();
    assert_eq!(rec.checkpoint.as_deref(), Some("gather"));
}

#[tokio::test]
async fn running_transition_retains_last_checkpoint() {
    // approve() moves awaiting -> running through set_state; a crash before
    // the next checkpoint must still leave a resumable row — the checkpoint
    // column is retained for detail-less states.
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let store = JobStore::new(inventory.pool().clone());

    let id = store.insert(&meta(true), None).await.unwrap();
    store
        .set_state(
            id,
            &JobState::AwaitingApproval {
                step: "lockout".to_string(),
            },
        )
        .await
        .unwrap();
    store.set_state(id, &JobState::Running).await.unwrap();

    let rec = store.get(id).await.unwrap();
    assert_eq!(rec.state, JobState::Running);
    assert_eq!(rec.checkpoint.as_deref(), Some("lockout"));

    store.set_state(id, &JobState::Interrupted).await.unwrap();
    assert_eq!(
        store.get(id).await.unwrap().checkpoint.as_deref(),
        Some("lockout")
    );

    // Detail-carrying states still replace the column: `failed` stores the error.
    store
        .set_state(
            id,
            &JobState::Failed {
                error: "boom".to_string(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store.get(id).await.unwrap().checkpoint.as_deref(),
        Some("boom")
    );
}

#[tokio::test]
async fn dropping_all_handles_interrupts_parked_job() {
    let h = harness().await;
    let id = h
        .jobs
        .submit(Arc::new(GateHandler), meta(true))
        .await
        .unwrap();
    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;

    // Runner teardown while the task is parked at its approval gate: every
    // Jobs handle is dropped (including the one inside the registry).
    let Harness {
        jobs,
        _registry,
        inventory,
        dir: _dir,
    } = h;
    let store = JobStore::new(inventory.pool().clone());
    drop(jobs);
    drop(_registry);

    // The parked task wakes on the shutdown signal and leaves the row
    // resumable instead of leaking (which would strand it at `awaiting`
    // forever, with no live task behind it).
    for _ in 0..3000 {
        if store.get(id).await.unwrap().state == JobState::Interrupted {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rec = store.get(id).await.unwrap();
    assert_eq!(rec.state, JobState::Interrupted);
    assert_eq!(rec.checkpoint.as_deref(), Some("lockout"));
}

#[tokio::test]
async fn handler_error_during_runner_drop_stays_failed() {
    // A handler error landing while the runner is torn down is a genuine
    // failure: it must persist as `failed`, not be rewritten to
    // `interrupted` just because shutdown coincided with it.
    let h = harness().await;
    let gate = Arc::new(Notify::new());
    let id = h
        .jobs
        .submit(
            Arc::new(ControlledFailHandler { gate: gate.clone() }),
            meta(false),
        )
        .await
        .unwrap();
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Running)).await;

    let Harness {
        jobs,
        _registry,
        inventory,
        dir: _dir,
    } = h;
    let store = JobStore::new(inventory.pool().clone());
    drop(jobs);
    drop(_registry);

    // Now release the handler — it errors after every Jobs handle is gone.
    gate.notify_one();

    for _ in 0..3000 {
        let state = store.get(id).await.unwrap().state;
        if matches!(
            state,
            JobState::Done | JobState::Failed { .. } | JobState::Interrupted
        ) {
            match state {
                JobState::Failed { error } => assert!(
                    error.contains("disk full"),
                    "failed state must carry the real cause: {error}"
                ),
                other => panic!("expected failed with real error, got {other:?}"),
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job {} did not reach a terminal state", id.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_receivers_are_not_orphaned_by_concurrent_purges() {
    // stream() must return a receiver that is already counted before the
    // senders lock is released — a purge racing it (a concurrent stream()
    // on another id, or job teardown) can then never evict the channel
    // between its creation and the subscribe, which would leave the
    // returned receiver bound to an orphaned channel emit() cannot reach.
    let h = harness().await;

    // Constant purge traffic: each stream() call evicts channels whose
    // receiver_count is zero.
    let purger = tokio::spawn({
        let jobs = h.jobs.clone();
        async move {
            for i in 0i64..50_000 {
                let _rx = jobs.stream(JobId(9_000_000 + i));
            }
        }
    });

    // Subscribers racing the purger on the same job must all observe an
    // event — an orphaned receiver would wait forever.
    let mut subs = Vec::new();
    for _ in 0..32 {
        subs.push(tokio::spawn({
            let jobs = h.jobs.clone();
            async move {
                let mut rx = jobs.stream(JobId(1));
                tokio::time::timeout(Duration::from_secs(10), rx.recv())
                    .await
                    .map(|r| r.is_ok())
                    .unwrap_or(false)
            }
        }));
    }

    let id = h
        .jobs
        .submit(Arc::new(GateHandler), meta(false))
        .await
        .unwrap();
    assert_eq!(id, JobId(1));
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;

    for sub in subs {
        assert!(sub.await.unwrap(), "stream() receiver was orphaned");
    }
    purger.abort();
}

#[tokio::test]
async fn destructive_steps_can_be_runtime_determined() {
    // The approval gate must apply to step names a handler only knows at
    // runtime (Task 9 recipes carry `destructive: bool` in YAML data).
    let h = harness().await;
    let id = h
        .jobs
        .submit(
            Arc::new(RecipeLikeHandler {
                gated: vec!["deploy_lockout".to_string()],
                step: "deploy_lockout".to_string(),
            }),
            meta(true),
        )
        .await
        .unwrap();

    let state = wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "deploy_lockout".to_string()
        }
    );

    h.jobs.approve(id).await.unwrap();
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
}

#[test]
fn awaiting_state_serializes_with_db_state_tag() {
    // The wire tag must match the `jobs.state` column (`awaiting`), not the
    // Rust variant name.
    let state = serde_json::to_value(JobState::AwaitingApproval {
        step: "lockout".to_string(),
    })
    .unwrap();
    assert_eq!(state, json!({ "state": "awaiting", "step": "lockout" }));

    let event = serde_json::to_value(remotease_jobs::JobEvent::State {
        state: JobState::AwaitingApproval {
            step: "lockout".to_string(),
        },
    })
    .unwrap();
    // The wire shape carries the whole JobState under `state` — the same
    // shape `/ws/jobs/{id}` has always emitted.
    assert_eq!(
        event,
        json!({ "kind": "state", "state": { "state": "awaiting", "step": "lockout" } })
    );
}

#[tokio::test]
async fn prune_logs_removes_only_old_logs_of_finished_jobs() {
    let h = harness().await;
    let done = h
        .jobs
        .submit(Arc::new(GateHandler), meta(false))
        .await
        .unwrap();
    wait_for(&h.jobs, done, |s| matches!(s, JobState::Done)).await;
    // A second finished job, left fresh.
    let fresh = h
        .jobs
        .submit(Arc::new(GateHandler), meta(false))
        .await
        .unwrap();
    wait_for(&h.jobs, fresh, |s| matches!(s, JobState::Done)).await;
    // A parked job with an old log must be kept.
    let parked = h
        .jobs
        .submit(Arc::new(GateHandler), meta(true))
        .await
        .unwrap();
    wait_for(&h.jobs, parked, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;

    let logs = h.dir.path().join("job-logs");
    let age = |id: JobId, days: u64| {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(logs.join(format!("{}.log", id.0)))
            .unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(days * 86_400))
            .unwrap();
    };
    age(done, 100);
    age(parked, 100);

    let removed = h
        .jobs
        .prune_logs(Duration::from_secs(90 * 86_400))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(!logs.join(format!("{}.log", done.0)).exists());
    assert!(logs.join(format!("{}.log", fresh.0)).exists());
    assert!(logs.join(format!("{}.log", parked.0)).exists());
    // The row survives and a pruned log reads back empty.
    assert!(h.jobs.get(done).await.is_ok());
    assert!(h.jobs.read_log(done).await.unwrap().is_empty());
}

/// Two destructive steps back to back: each needs its own human decision.
struct TwoGates;

#[async_trait]
impl JobHandler for TwoGates {
    fn destructive_steps(&self) -> Vec<String> {
        vec!["lockout".to_string(), "wipe".to_string()]
    }

    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.checkpoint("lockout").await?;
        job.log("lockout done").await?;
        job.checkpoint("wipe").await?;
        job.log("wipe done").await?;
        Ok(json!({ "result": "ok" }))
    }
}

fn awaiting(step: &str) -> impl Fn(&JobState) -> bool + '_ {
    move |s| matches!(s, JobState::AwaitingApproval { step: x } if x == step)
}

/// An approval is for one gate. Approving the same gate a second time (a
/// double click, the UI and the CLI at once) must not leave a permit that
/// waves the *next* destructive step through unattended.
#[tokio::test]
async fn approving_twice_never_skips_the_next_gate() {
    let h = harness().await;
    let id = h.jobs.submit(Arc::new(TwoGates), meta(true)).await.unwrap();
    wait_for(&h.jobs, id, awaiting("lockout")).await;

    h.jobs.approve(id).await.unwrap();
    let second = h.jobs.approve_at(id, "lockout").await;
    assert!(second.is_err(), "the gate was already released: {second:?}");

    // The job reaches `wipe` and must stop there for a fresh decision.
    wait_for(&h.jobs, id, awaiting("wipe")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rec = h.jobs.get(id).await.unwrap();
    assert!(
        matches!(rec.state, JobState::AwaitingApproval { ref step } if step == "wipe"),
        "the second destructive step ran without its own approval: {:?}",
        rec.state
    );
    let log = h.jobs.read_log(id).await.unwrap();
    assert!(!log.iter().any(|l| l == "wipe done"), "{log:?}");

    h.jobs.approve(id).await.unwrap();
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
}

/// Two approvals made while looking at the same gate race each other: one
/// releases it, the other must not be mistaken for a decision about the next
/// gate the job reaches a moment later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_approvals_of_one_gate_release_exactly_that_gate() {
    let h = harness().await;
    for round in 0..25 {
        let id = h.jobs.submit(Arc::new(TwoGates), meta(true)).await.unwrap();
        wait_for(&h.jobs, id, awaiting("lockout")).await;

        let (a, b) = tokio::join!(
            h.jobs.approve_at(id, "lockout"),
            h.jobs.approve_at(id, "lockout")
        );
        assert_eq!(
            [a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count(),
            1,
            "round {round}: exactly one of two racing approvals wins ({a:?} / {b:?})"
        );
        let loser = if a.is_err() { a } else { b };
        assert!(
            matches!(
                loser,
                Err(JobError::NotAwaiting(_) | JobError::GateMoved { .. })
            ),
            "round {round}: {loser:?}"
        );

        wait_for(&h.jobs, id, awaiting("wipe")).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        let rec = h.jobs.get(id).await.unwrap();
        assert!(
            matches!(rec.state, JobState::AwaitingApproval { ref step } if step == "wipe"),
            "round {round}: second gate was skipped: {:?}",
            rec.state
        );
        h.jobs.approve_at(id, "wipe").await.unwrap();
        wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    }
}

/// An approval that was decided for `lockout` cannot release `wipe`.
#[tokio::test]
async fn an_approval_for_an_earlier_gate_is_refused_at_a_later_one() {
    let h = harness().await;
    let id = h.jobs.submit(Arc::new(TwoGates), meta(true)).await.unwrap();
    wait_for(&h.jobs, id, awaiting("lockout")).await;
    h.jobs.approve_at(id, "lockout").await.unwrap();
    wait_for(&h.jobs, id, awaiting("wipe")).await;

    let stale = h.jobs.approve_at(id, "lockout").await.unwrap_err();
    match &stale {
        JobError::GateMoved {
            expected, actual, ..
        } => {
            assert_eq!((expected.as_str(), actual.as_str()), ("lockout", "wipe"));
        }
        other => panic!("expected GateMoved, got {other:?}"),
    }
    assert!(
        stale.to_string().contains("no longer parked at 'lockout'"),
        "{stale}"
    );
    assert!(matches!(
        h.jobs.get(id).await.unwrap().state,
        JobState::AwaitingApproval { ref step } if step == "wipe"
    ));

    // Approving the step you can see works; so does the step-less form.
    h.jobs.approve_at(id, "wipe").await.unwrap();
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
}

#[tokio::test]
async fn approving_a_job_that_is_not_waiting_is_an_error_not_a_state_change() {
    let h = harness().await;
    let done = h
        .jobs
        .submit(Arc::new(RecordOnlyHandler), meta(true))
        .await
        .unwrap();
    wait_for(&h.jobs, done, |s| matches!(s, JobState::Done)).await;
    assert!(h.jobs.approve(done).await.is_err());
    assert_eq!(h.jobs.get(done).await.unwrap().state, JobState::Done);
    assert!(h.jobs.approve(JobId(424_242)).await.is_err(), "unknown id");
    assert!(h.jobs.approve(JobId(-1)).await.is_err(), "negative id");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_jobs_at_once_all_finish_with_their_own_logs() {
    let h = harness().await;
    let mut ids = Vec::new();
    for _ in 0..40 {
        ids.push(
            h.jobs
                .submit(Arc::new(RecordOnlyHandler), meta(false))
                .await
                .unwrap(),
        );
    }
    for id in &ids {
        wait_for(&h.jobs, *id, |s| matches!(s, JobState::Done)).await;
    }
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        assert!(seen.insert(id.0), "duplicate job id {}", id.0);
        let log = h.jobs.read_log(id).await.unwrap();
        assert_eq!(
            log,
            ["checkpoint: gather", "finished"],
            "job {} log was mixed with another job's",
            id.0
        );
    }
    assert_eq!(h.jobs.list().await.unwrap().len(), 40);
}

#[tokio::test]
async fn cancelled_state_round_trips_through_store() {
    let h = harness().await;
    let store = JobStore::new(h.inventory.pool().clone());
    let id = store.insert(&meta(false), None).await.unwrap();
    store.set_state(id, &JobState::Cancelled).await.unwrap();
    let rec = store.get(id).await.unwrap();
    assert_eq!(rec.state, JobState::Cancelled);
}

#[tokio::test]
async fn cancel_running_job_stops_before_next_checkpoint() {
    let h = harness().await;
    let gate = Arc::new(Notify::new());
    let id = h
        .jobs
        .submit(Arc::new(SlowHandler { gate: gate.clone() }), meta(false))
        .await
        .unwrap();

    wait_for(&h.jobs, id, |s| matches!(s, JobState::Running)).await;
    h.jobs.cancel(id).await.unwrap();
    gate.notify_one();

    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Cancelled)).await;
    assert_eq!(state, JobState::Cancelled);
}

#[tokio::test]
async fn cancel_awaiting_job_wakes_and_finishes_cancelled() {
    let h = harness().await;
    let id = h
        .jobs
        .submit(Arc::new(GateHandler), meta(true))
        .await
        .unwrap();

    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.cancel(id).await.unwrap();

    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Cancelled)).await;
    assert_eq!(state, JobState::Cancelled);
    // The approval wait does not get mistaken for approval: the job never
    // logs "approved" or runs its post-checkpoint line.
    let log = h.jobs.read_log(id).await.unwrap();
    assert!(!log.iter().any(|l| l.starts_with("approved")));
    assert!(!log.iter().any(|l| l == "resumed"));
}

#[tokio::test]
async fn cancel_terminal_job_is_rejected_and_survives_restart() {
    let h = harness().await;

    let done = h
        .jobs
        .submit(Arc::new(RecordOnlyHandler), meta(false))
        .await
        .unwrap();
    wait_for(&h.jobs, done, |s| matches!(s, JobState::Done)).await;
    assert!(h.jobs.cancel(done).await.is_err());

    let gated = h
        .jobs
        .submit(Arc::new(GateHandler), meta(true))
        .await
        .unwrap();
    wait_for(&h.jobs, gated, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.cancel(gated).await.unwrap();
    wait_for(&h.jobs, gated, |s| matches!(s, JobState::Cancelled)).await;
    assert!(h.jobs.cancel(gated).await.is_err(), "already cancelled");

    // A restart's `resume_pending` only heals in-flight rows — `Cancelled`
    // is terminal and must come back unchanged, not `Interrupted`.
    h.jobs.resume_pending().await.unwrap();
    let rec = h.jobs.get(gated).await.unwrap();
    assert_eq!(rec.state, JobState::Cancelled);
}

//! The async job runner: one tokio task per submitted job, a per-job
//! broadcast channel for log + state events, and an approval gate driven by
//! the handler's checkpoints.
//!
//! Durability lives in [`JobStore`] (the `jobs` table); a job's handler and
//! its running task are in-memory only. A process restart therefore cannot
//! re-run a job — [`Jobs::resume_pending`] moves in-flight rows to
//! `Interrupted`, retaining the last checkpoint so the job can be
//! re-submitted and resume from where it stopped (spec §9).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_registry::{
    Actor, CallCtx, CapabilityError, JobHandler, JobMeta, JobRun, JobsHandle, Registry, StepStatus,
    Telemetry,
};
use remotease_secrets::SecretStore;
use serde::Serialize;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;

use crate::store::{JobError, JobId, JobRecord, JobState, JobStore};

/// The error a checkpoint parked at `AwaitingApproval` returns when the
/// runner's last handle drops. `run_job` rewrites an error ending in this
/// sentence to `interrupted` — a suffix match because boundaries like the
/// plugin ABI re-wrap it with the `internal error:` display prefix. Any
/// other handler `Err` is a genuine failure and is persisted as `failed`,
/// even when it coincides with runner teardown.
const RUNNER_DROPPED: &str = "job runner dropped while awaiting approval";

/// Sentinel a cancelled job's checkpoint/log call returns — cooperative
/// cancellation checks for this exact message to route `run_job`'s outcome
/// to `Cancelled` instead of `Failed`. The in-flight step (if any) finishes
/// naturally; only the step *boundary* is where cancellation takes effect.
const JOB_CANCELLED: &str = "job cancelled by user";

/// Most log lines a `read_log` backlog ever returns — the durable file
/// keeps everything; the API view is bounded.
const READ_LOG_MAX_LINES: usize = 2000;

/// One item on a job's event stream: an appended log line or a state change.
/// Serializes as `{"kind": "log", "line": ...}` / `{"kind": "state",
/// "state": ...}` — the same shape the UI consumes on `/ws/jobs/{id}`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JobEvent {
    Log { line: String },
    State { state: JobState },
    Step { name: String, status: StepStatus },
}

struct JobsInner {
    store: JobStore,
    inventory: Inventory,
    secrets: Arc<SecretStore>,
    /// Set by [`Jobs::attach_registry`] after the registry is built — the
    /// registry needs the jobs handle at construction, so the runner's
    /// `CallCtx.registry` is filled in late.
    registry: OnceLock<Registry>,
    /// Opt-in local telemetry sink, set by [`Jobs::attach_telemetry`] at
    /// boot. Consulted once per job — when it reaches a terminal state.
    telemetry: OnceLock<Arc<dyn Telemetry>>,
    /// Weak self for building `CallCtx.jobs` without an ownership cycle.
    me: Weak<JobsInner>,
    /// Directory holding one `<job-id>.log` file per job (durable job log).
    log_dir: PathBuf,
    senders: Mutex<HashMap<i64, broadcast::Sender<JobEvent>>>,
    /// Live approval waiters: job id → notifier a checkpoint is blocked on.
    approvals: Mutex<HashMap<i64, Arc<Notify>>>,
    /// Job ids flagged for cooperative cancellation — checked by
    /// `JobRunCtx::checkpoint`/`log` at each call, not enforced mid-step.
    cancels: Mutex<HashSet<i64>>,
    tasks: Mutex<HashMap<i64, JoinHandle<()>>>,
    /// `true` once the last `Jobs` handle is gone. Parked checkpoints watch
    /// this so a dropped runner cannot leak a task (and its `Arc<JobsInner>`)
    /// at `AwaitingApproval` forever.
    shutdown: watch::Sender<bool>,
    /// Job ids whose `log_ref` was already persisted — `set_log_ref` is a
    /// once-per-job write, not per log line.
    logged: Mutex<HashSet<i64>>,
}

/// Fires the runner's shutdown signal when the last `Jobs` handle holding
/// one drops. Shared by every `Jobs` clone; the `CallCtx` jobs handle skips
/// it so a running task cannot veto runner shutdown.
struct ShutdownGuard(watch::Sender<bool>);

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        self.0.send_modify(|fired| *fired = true);
    }
}

impl JobsInner {
    /// Subscribe to `id`'s channel, creating it lazily. The receiver is
    /// registered while the map lock is still held, so a concurrent purge
    /// (another `receiver_for`, or `finish` releasing a terminal job's
    /// channel) can never evict the channel between its creation and the
    /// subscribe — that would leave the returned receiver bound to an
    /// orphaned channel `emit` can no longer reach.
    fn receiver_for(&self, id: i64) -> broadcast::Receiver<JobEvent> {
        let mut senders = self.senders.lock().expect("senders lock poisoned");
        // A sender with no receivers delivers nothing — evict stale ones so
        // `stream()` on arbitrary ids cannot grow the map without bound.
        senders.retain(|_, tx| tx.receiver_count() > 0);
        senders
            .entry(id)
            .or_insert_with(|| broadcast::channel(256).0)
            .subscribe()
    }

    /// Broadcast to `id`'s subscribers if a channel exists. Unsubscribed
    /// jobs keep no channel — emitting on one is a no-op.
    fn emit(&self, id: JobId, ev: JobEvent) {
        if let Some(tx) = self
            .senders
            .lock()
            .expect("senders lock poisoned")
            .get(&id.0)
        {
            let _ = tx.send(ev);
        }
    }

    fn is_cancelled(&self, id: JobId) -> bool {
        self.cancels
            .lock()
            .expect("cancels lock poisoned")
            .contains(&id.0)
    }

    fn approval_notify(&self, id: JobId) -> Arc<Notify> {
        self.approvals
            .lock()
            .expect("approvals lock poisoned")
            .entry(id.0)
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    fn log_path(&self, id: JobId) -> PathBuf {
        self.log_dir.join(format!("{}.log", id.0))
    }

    /// Append one line to the job's durable log file and broadcast it.
    /// `log_dir` already exists — `submit` creates it before the task
    /// starts — and `log_ref` is written once per job, not per line.
    async fn append_log(&self, id: JobId, line: &str) -> Result<(), JobError> {
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path(id))
            .await?;
        file.write_all(line.as_bytes()).await?;
        file.write_all(b"\n").await?;
        if !self
            .logged
            .lock()
            .expect("logged lock poisoned")
            .contains(&id.0)
        {
            self.store.set_log_ref(id, &format!("{}.log", id.0)).await?;
            self.logged
                .lock()
                .expect("logged lock poisoned")
                .insert(id.0);
        }
        self.emit(
            id,
            JobEvent::Log {
                line: line.to_string(),
            },
        );
        Ok(())
    }

    /// Build the `CallCtx` the handler runs against. `jobs` points back at
    /// this runner through the weak self-reference.
    fn call_ctx(&self, actor: &Actor) -> Result<CallCtx, JobError> {
        let registry = self.registry.get().cloned().ok_or(JobError::NotAttached)?;
        let inner = self.me.upgrade().ok_or(JobError::NotAttached)?;
        let jobs: Arc<dyn JobsHandle> = Arc::new(Jobs {
            inner,
            _guard: None,
        });
        Ok(CallCtx {
            actor: actor.clone(),
            registry,
            inventory: self.inventory.clone(),
            secrets: Arc::clone(&self.secrets),
            jobs,
            in_job: None,
        })
    }

    /// The task body for one job: `queued` → `running` → handler →
    /// `done`/`failed`, emitting state changes and persisting every
    /// transition as it happens.
    async fn run_job(self: Arc<Self>, id: JobId, handler: Arc<dyn JobHandler>, meta: JobMeta) {
        if *self.shutdown.borrow() {
            // The runner is gone before this task started — leave the row
            // resumable rather than stranded at `queued`/`running`.
            self.finish(id, &meta, JobState::Interrupted).await;
            return;
        }
        if let Err(e) = self.store.set_state(id, &JobState::Running).await {
            tracing::error!(job = id.0, "could not mark job running: {e}");
            return;
        }
        self.emit(
            id,
            JobEvent::State {
                state: JobState::Running,
            },
        );

        let outcome = match self.call_ctx(&meta.actor) {
            Ok(mut ctx) => {
                let job: Arc<dyn JobRun> = Arc::new(JobRunCtx {
                    id,
                    inner: Arc::clone(&self),
                    requires_approval: meta.requires_approval,
                    destructive: handler.destructive_steps(),
                    gate_passed: AtomicBool::new(false),
                });
                // The handler's ctx carries the run so job-aware consumers
                // (e.g. the plugin host's `job_checkpoint`/`job_log` bridge)
                // route to this job rather than seeing "not in a job".
                ctx.in_job = Some(Arc::clone(&job));
                handler.run(&ctx, &*job).await
            }
            Err(e) => Err(CapabilityError::Internal(e.to_string())),
        };

        match outcome {
            Ok(value) => {
                // A cancel accepted while the handler was mid-step (and
                // which never hit another checkpoint/log) must still win.
                let cancelled = self.is_cancelled(id);
                // The jobs table has no result column; the output lands in
                // the runner's app_kv scope instead.
                if let Err(e) = self
                    .inventory
                    .kv("_jobs")
                    .set(&format!("result:{}", id.0), &value)
                    .await
                {
                    tracing::warn!(job = id.0, "could not persist job result: {e}");
                }
                if cancelled {
                    let _ = self.append_log(id, "job cancelled by user").await;
                    self.finish(id, &meta, JobState::Cancelled).await;
                } else {
                    self.finish(id, &meta, JobState::Done).await;
                }
            }
            // Wasm jobs see the sentinel wrapped by the host/guest error
            // boundary (e.g. "internal error: job cancelled by user").
            Err(CapabilityError::Internal(msg)) if msg.ends_with(JOB_CANCELLED) => {
                let _ = self.append_log(id, "job cancelled by user").await;
                self.finish(id, &meta, JobState::Cancelled).await;
            }
            Err(CapabilityError::Internal(msg))
                if *self.shutdown.borrow() && msg.ends_with(RUNNER_DROPPED) =>
            {
                // The runner was dropped while the job was parked at an
                // approval gate — leave the row resumable instead of
                // `failed`. Only the shutdown-induced error lands here;
                // a genuine handler error keeps its real cause in `failed`.
                let _ = self.append_log(id, "job interrupted: runner dropped").await;
                self.finish(id, &meta, JobState::Interrupted).await;
            }
            Err(e) => {
                let _ = self.append_log(id, &format!("job failed: {e}")).await;
                // Bounded: the message surfaces to the user via the API, so
                // it must never carry a large (or material-bearing) blob.
                let error: String = e.to_string().chars().take(512).collect();
                self.finish(id, &meta, JobState::Failed { error }).await;
            }
        }
    }

    /// Persist + broadcast a terminal state and release the job's slots.
    /// Emits exactly one `job_finished{capability,state}` telemetry event
    /// — capability name + state code only (docs/telemetry.md) — AFTER
    /// the store write, so a telemetry reader never sees completion while
    /// the job API still reports running.
    async fn finish(&self, id: JobId, meta: &JobMeta, state: JobState) {
        if let Err(e) = self.store.set_state(id, &state).await {
            tracing::error!(job = id.0, "could not persist final job state: {e}");
        }
        if let Some(sink) = self.telemetry.get() {
            sink.emit(
                "job_finished",
                serde_json::json!({"capability": meta.capability, "state": state.as_str()}),
            )
            .await;
        }
        self.emit(id, JobEvent::State { state });
        self.approvals
            .lock()
            .expect("approvals lock poisoned")
            .remove(&id.0);
        self.cancels
            .lock()
            .expect("cancels lock poisoned")
            .remove(&id.0);
        self.tasks
            .lock()
            .expect("tasks lock poisoned")
            .remove(&id.0);
        self.logged
            .lock()
            .expect("logged lock poisoned")
            .remove(&id.0);
        // A terminal job with no subscribers keeps no channel; the last
        // receiver's drop is also caught by the next `receiver_for` purge.
        let mut senders = self.senders.lock().expect("senders lock poisoned");
        if senders
            .get(&id.0)
            .is_some_and(|tx| tx.receiver_count() == 0)
        {
            senders.remove(&id.0);
        }
    }
}

/// The [`JobRun`] surface a handler sees: durable checkpoints and a
/// durable+streamed log.
struct JobRunCtx {
    id: JobId,
    inner: Arc<JobsInner>,
    requires_approval: bool,
    /// Steps this handler gates behind approval
    /// ([`JobHandler::destructive_steps`]), snapshotted when the job ran.
    destructive: Vec<String>,
    /// Flipped after a gated approval resolves — the proof
    /// `provider.create`/`provider.delete` check before spending.
    gate_passed: AtomicBool,
}

#[async_trait]
impl JobRun for JobRunCtx {
    /// Record `step` durably. The pause at `AwaitingApproval` applies only
    /// when the job was submitted `requires_approval` AND the handler flags
    /// `step` as destructive — progress checkpoints never gate the job.
    async fn checkpoint(&self, step: &str) -> Result<(), CapabilityError> {
        if self.inner.is_cancelled(self.id) {
            return Err(CapabilityError::Internal(JOB_CANCELLED.to_string()));
        }
        let gated = self.requires_approval && self.destructive.iter().any(|s| s == step);
        if !gated {
            self.inner
                .store
                .set_checkpoint(self.id, step)
                .await
                .map_err(|e| CapabilityError::Internal(e.to_string()))?;
            // Route through append_log so the durable file sees the same
            // checkpoint lines as gated ones — broadcast alone is lossy.
            self.inner
                .append_log(self.id, &format!("checkpoint: {step}"))
                .await
                .map_err(|e| CapabilityError::Internal(e.to_string()))?;
            return Ok(());
        }

        // Register the notifier before publishing `awaiting`: approve() can
        // only fire once the row shows the checkpoint, and notify_one's
        // stored permit makes an early signal stick.
        let notify = self.inner.approval_notify(self.id);
        let state = JobState::AwaitingApproval {
            step: step.to_string(),
        };
        self.inner
            .store
            .set_state(self.id, &state)
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))?;
        self.inner.emit(self.id, JobEvent::State { state });

        // Also watch the runner's lifetime: if every `Jobs` handle is gone
        // while parked here, waiting on the approval notifier alone would
        // leak this task (and its `Arc<JobsInner>`) forever.
        let mut shutdown = self.inner.shutdown.subscribe();
        if *shutdown.borrow_and_update() {
            return Err(CapabilityError::Internal(RUNNER_DROPPED.to_string()));
        }
        tokio::select! {
            _ = notify.notified() => {}
            _ = shutdown.changed() => {
                return Err(CapabilityError::Internal(RUNNER_DROPPED.to_string()));
            }
        }
        // cancel() also fires this notifier — a parked job isn't left
        // waiting on a human who will never approve it — so the wake does
        // not by itself mean approval. The row stays at `awaiting` in that
        // case (only approve() moves it to `running`); check which woke us.
        if self.inner.is_cancelled(self.id) {
            return Err(CapabilityError::Internal(JOB_CANCELLED.to_string()));
        }
        // approve() already moved the row back to `running`.
        self.inner
            .append_log(self.id, &format!("approved at checkpoint: {step}"))
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))?;
        self.gate_passed.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn gate_passed(&self) -> bool {
        self.gate_passed.load(Ordering::SeqCst)
    }

    async fn log(&self, line: &str) -> Result<(), CapabilityError> {
        if self.inner.is_cancelled(self.id) {
            return Err(CapabilityError::Internal(JOB_CANCELLED.to_string()));
        }
        self.inner
            .append_log(self.id, line)
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))
    }

    async fn step(&self, name: &str, status: StepStatus) -> Result<(), CapabilityError> {
        self.inner
            .store
            .set_step(self.id, name, status)
            .await
            .map_err(|e| CapabilityError::Internal(e.to_string()))?;
        self.inner.emit(
            self.id,
            JobEvent::Step {
                name: name.to_string(),
                status,
            },
        );
        Ok(())
    }
}

/// The durable job runner. Cheap to clone; all clones share the same store,
/// channels, and task set.
#[derive(Clone)]
pub struct Jobs {
    inner: Arc<JobsInner>,
    /// Held for its Drop: the last guarded handle dropping fires the
    /// runner's shutdown signal and releases parked checkpoints. The
    /// `CallCtx` jobs handle carries `None` — a running task must not keep
    /// the runner "alive".
    _guard: Option<Arc<ShutdownGuard>>,
}

impl Jobs {
    /// `log_dir` holds one `<job-id>.log` file per job; the row's `log_ref`
    /// stores the file name.
    pub fn new(
        inventory: Inventory,
        secrets: Arc<SecretStore>,
        log_dir: impl Into<PathBuf>,
    ) -> Self {
        let inner = Arc::new_cyclic(|me: &Weak<JobsInner>| JobsInner {
            store: JobStore::new(inventory.pool().clone()),
            inventory,
            secrets,
            registry: OnceLock::new(),
            telemetry: OnceLock::new(),
            me: me.clone(),
            log_dir: log_dir.into(),
            senders: Mutex::new(HashMap::new()),
            approvals: Mutex::new(HashMap::new()),
            cancels: Mutex::new(HashSet::new()),
            tasks: Mutex::new(HashMap::new()),
            shutdown: watch::Sender::new(false),
            logged: Mutex::new(HashSet::new()),
        });
        Self {
            _guard: Some(Arc::new(ShutdownGuard(inner.shutdown.clone()))),
            inner,
        }
    }

    /// Point the runner at the registry it lives inside. Call once after
    /// `Registry::new(...)` — the registry needs the jobs handle first, so
    /// the runner cannot take the registry in `new`.
    pub fn attach_registry(&self, registry: Registry) {
        let _ = self.inner.registry.set(registry);
    }

    /// Attach the opt-in local telemetry sink consulted when a job reaches
    /// a terminal state. Call once at boot, like [`Self::attach_registry`].
    pub fn attach_telemetry(&self, telemetry: Arc<dyn Telemetry>) {
        let _ = self.inner.telemetry.set(telemetry);
    }

    /// A jobs handle that does not count toward the runner's lifetime.
    /// Handles stored inside `JobsInner`-owned objects (the registry's
    /// `CallCtx.jobs`, and any jobs handle handed into a running task) must
    /// use this — a guarded handle stored there would make the runner keep
    /// itself alive through its own tasks forever.
    pub fn detached(&self) -> Jobs {
        Jobs {
            inner: Arc::clone(&self.inner),
            _guard: None,
        }
    }

    /// Insert the job row (`queued`) and spawn its task.
    pub async fn submit(
        &self,
        handler: Arc<dyn JobHandler>,
        meta: JobMeta,
    ) -> Result<JobId, JobError> {
        if self.inner.registry.get().is_none() {
            return Err(JobError::NotAttached);
        }
        if *self.inner.shutdown.borrow() {
            return Err(JobError::Shutdown);
        }
        tokio::fs::create_dir_all(&self.inner.log_dir).await?;
        let summary = handler.summary();
        let id = self.inner.store.insert(&meta, summary.as_deref()).await?;
        let inner = Arc::clone(&self.inner);
        let handle = tokio::spawn(inner.run_job(id, handler, meta));
        self.inner
            .tasks
            .lock()
            .expect("tasks lock poisoned")
            .insert(id.0, handle);
        Ok(id)
    }

    /// Release a job paused at an approval checkpoint. Errors when the job
    /// is not awaiting, or when the awaiting row has no live task behind it
    /// (a crash orphan — healed to `interrupted` instead of ghost-approved).
    pub async fn approve(&self, id: JobId) -> Result<(), JobError> {
        self.approve_inner(id, None).await
    }

    /// Like [`approve`](Self::approve), but only for the gate the approver
    /// was looking at. If the job has already moved on to a different
    /// destructive step (a double click, a slow second client), the decision
    /// was not made about *that* step, so it is refused with
    /// [`JobError::GateMoved`] instead of waving the new gate through.
    pub async fn approve_at(&self, id: JobId, step: &str) -> Result<(), JobError> {
        self.approve_inner(id, Some(step)).await
    }

    async fn approve_inner(&self, id: JobId, expected: Option<&str>) -> Result<(), JobError> {
        let rec = self.inner.store.get(id).await?;
        let JobState::AwaitingApproval { step } = &rec.state else {
            return Err(JobError::NotAwaiting(id.0));
        };
        if let Some(expected) = expected
            && expected != step
        {
            return Err(JobError::GateMoved {
                job: id.0,
                expected: expected.to_owned(),
                actual: step.clone(),
            });
        }
        let live = self
            .inner
            .tasks
            .lock()
            .expect("tasks lock poisoned")
            .get(&id.0)
            .map(|h| !h.is_finished())
            .unwrap_or(false);
        if !live {
            self.inner
                .store
                .set_state(id, &JobState::Interrupted)
                .await?;
            self.inner.emit(
                id,
                JobEvent::State {
                    state: JobState::Interrupted,
                },
            );
            return Err(JobError::NotAwaiting(id.0));
        }
        // Compare-and-set: of two approvals racing for the same gate, exactly
        // one wins; the other gets NotAwaiting and releases nothing.
        if !self.inner.store.release_if_awaiting(id, step).await? {
            return Err(JobError::NotAwaiting(id.0));
        }
        self.inner.emit(
            id,
            JobEvent::State {
                state: JobState::Running,
            },
        );
        if let Some(notify) = self
            .inner
            .approvals
            .lock()
            .expect("approvals lock poisoned")
            .get(&id.0)
        {
            notify.notify_one();
        }
        Ok(())
    }

    /// Flag `id` for cooperative cancellation. Valid from `Queued`,
    /// `Running`, or `AwaitingApproval` — anything terminal (including an
    /// already-`Cancelled` job) is refused. Does not abort an in-flight
    /// step: the handler notices the flag at its next `checkpoint`/`log`
    /// call and the job finishes as `Cancelled` from there. A job parked at
    /// an approval gate is woken immediately so it doesn't wait for a
    /// human that will never approve it.
    pub async fn cancel(&self, id: JobId) -> Result<(), JobError> {
        let rec = self.inner.store.get(id).await?;
        let awaiting = matches!(rec.state, JobState::AwaitingApproval { .. });
        match rec.state {
            JobState::Queued | JobState::Running | JobState::AwaitingApproval { .. } => {}
            _ => return Err(JobError::NotCancellable(id.0)),
        }
        // An awaiting row with no live task has no waiter to consume the
        // flag — settle it directly rather than leaving it parked.
        if awaiting
            && !self
                .inner
                .tasks
                .lock()
                .expect("tasks lock poisoned")
                .contains_key(&id.0)
        {
            self.inner.store.set_state(id, &JobState::Cancelled).await?;
            self.inner.emit(
                id,
                JobEvent::State {
                    state: JobState::Cancelled,
                },
            );
            return Ok(());
        }
        self.inner
            .cancels
            .lock()
            .expect("cancels lock poisoned")
            .insert(id.0);
        if awaiting
            && let Some(notify) = self
                .inner
                .approvals
                .lock()
                .expect("approvals lock poisoned")
                .get(&id.0)
        {
            notify.notify_one();
        }
        Ok(())
    }

    /// Subscribe to a job's log lines and state changes. The channel is
    /// created lazily — subscribing for a not-yet-submitted id works.
    /// Receivers only see events after they subscribe.
    pub fn stream(&self, id: JobId) -> broadcast::Receiver<JobEvent> {
        self.inner.receiver_for(id.0)
    }

    pub async fn get(&self, id: JobId) -> Result<JobRecord, JobError> {
        self.inner.store.get(id).await
    }

    pub async fn list(&self) -> Result<Vec<JobRecord>, JobError> {
        self.inner.store.list().await
    }

    /// The job's durable log backlog (oldest first, capped at the last
    /// [`READ_LOG_MAX_LINES`]). The WS stream only carries lines emitted
    /// after subscribe, so a late-attaching viewer — e.g. an approver who
    /// needs the order details a provision job logged before its `create`
    /// checkpoint — reads the history here.
    pub async fn read_log(&self, id: JobId) -> Result<Vec<String>, JobError> {
        let path = self.inner.log_path(id);
        match tokio::fs::read_to_string(&path).await {
            Ok(text) => {
                let lines: Vec<&str> = text.lines().collect();
                Ok(lines
                    .iter()
                    .skip(lines.len().saturating_sub(READ_LOG_MAX_LINES))
                    .map(|l| l.to_string())
                    .collect())
            }
            // No log file yet means no lines — the job may not have logged.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(JobError::Io(e)),
        }
    }

    /// Delete job log files not modified for `max_age`, for jobs that are
    /// finished (or no longer in the database). Rows, results and the
    /// audit trail are untouched; a pruned log reads back as empty.
    /// Returns how many files were removed.
    pub async fn prune_logs(&self, max_age: std::time::Duration) -> Result<usize, JobError> {
        let mut dir = match tokio::fs::read_dir(&self.inner.log_dir).await {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(JobError::Io(e)),
        };
        let cutoff = std::time::SystemTime::now()
            .checked_sub(max_age)
            .unwrap_or(std::time::UNIX_EPOCH);
        let mut removed = 0;
        while let Some(entry) = dir.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name
                .strip_suffix(".log")
                .and_then(|n| n.parse::<i64>().ok())
            else {
                continue;
            };
            let old = entry
                .metadata()
                .await
                .and_then(|m| m.modified())
                .is_ok_and(|t| t < cutoff);
            if !old {
                continue;
            }
            let finished = match self.inner.store.get(JobId(id)).await {
                Ok(rec) => matches!(
                    rec.state,
                    JobState::Done | JobState::Failed { .. } | JobState::Interrupted
                ),
                Err(JobError::NotFound(_)) => true,
                Err(_) => false,
            };
            if finished && tokio::fs::remove_file(entry.path()).await.is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// The JSON value the handler returned, persisted under the runner's
    /// `_jobs` app_kv scope (`result:<id>`).
    pub async fn result(&self, id: JobId) -> Result<Option<Value>, JobError> {
        Ok(self
            .inner
            .inventory
            .kv("_jobs")
            .get(&format!("result:{}", id.0))
            .await?)
    }

    /// Boot-time recovery. In-flight rows (`queued`/`running`/`awaiting`)
    /// cannot resume in place — their handlers are in-memory — so each is
    /// marked `interrupted`, keeping its checkpoint so a re-submission can
    /// pick up where it stopped.
    pub async fn resume_pending(&self) -> Result<(), JobError> {
        let ids = self.inner.store.interrupt_inflight().await?;
        for id in &ids {
            self.inner.emit(
                *id,
                JobEvent::State {
                    state: JobState::Interrupted,
                },
            );
        }
        if !ids.is_empty() {
            tracing::info!(
                count = ids.len(),
                "marked in-flight jobs interrupted on restart"
            );
        }
        Ok(())
    }
}

#[async_trait]
impl JobsHandle for Jobs {
    async fn submit(
        &self,
        handler: Arc<dyn JobHandler>,
        meta: JobMeta,
    ) -> Result<i64, CapabilityError> {
        Jobs::submit(self, handler, meta)
            .await
            .map(|id| id.0)
            .map_err(into_capability_err)
    }

    async fn approve(&self, job_id: i64) -> Result<(), CapabilityError> {
        Jobs::approve(self, JobId(job_id))
            .await
            .map_err(into_capability_err)
    }

    async fn active_jobs(&self, capabilities: &[String]) -> Result<usize, CapabilityError> {
        let names: HashSet<&str> = capabilities.iter().map(String::as_str).collect();
        let records = Jobs::list(self).await.map_err(into_capability_err)?;
        Ok(records
            .iter()
            .filter(|rec| {
                names.contains(rec.capability.as_str())
                    && matches!(
                        rec.state,
                        JobState::Queued | JobState::Running | JobState::AwaitingApproval { .. }
                    )
            })
            .count())
    }
}

fn into_capability_err(e: JobError) -> CapabilityError {
    match e {
        JobError::NotFound(id) => CapabilityError::NotFound(format!("job {id}")),
        JobError::NotAwaiting(id) => {
            CapabilityError::InvalidInput(format!("job {id} is not awaiting approval"))
        }
        other => CapabilityError::Internal(other.to_string()),
    }
}

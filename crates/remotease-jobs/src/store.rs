//! Durable job state on the `jobs` table (spec §6, owned by
//! `remotease-inventory`'s migration).
//!
//! Row layout reused by this crate:
//! - `state` holds the [`JobState`] discriminant: `queued`, `running`,
//!   `awaiting`, `done`, `failed`, `interrupted`.
//! - `checkpoint` is the state-detail slot: the step name while `awaiting`,
//!   the error message while `failed`, and the last recorded checkpoint for
//!   detail-less states (retained so an interrupted job stays resumable from
//!   where it stopped).
//! - `log_ref` is the file name (relative to the runner's log dir) of the
//!   job's log, set on the first logged line.
//!
//! Raw job inputs are never stored — the table carries `capability` and
//! `actor` only; input hashing is the audit table's job.

use std::time::{SystemTime, UNIX_EPOCH};

use remotease_registry::{Actor, JobMeta, StepStatus};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool, sqlite::SqliteRow};

/// Identifier of a durable job row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobId(pub i64);

/// Lifecycle of a job. In-flight states (`Queued`, `Running`,
/// `AwaitingApproval`) cannot survive a process restart — the handler is
/// in-memory — so `resume_pending` moves them to `Interrupted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    /// Paused at a named destructive checkpoint until a human approves.
    /// Serialized as `awaiting` to match the `jobs.state` column.
    #[serde(rename = "awaiting")]
    AwaitingApproval {
        step: String,
    },
    Done,
    Failed {
        error: String,
    },
    /// Was in-flight when the process stopped; resumable by re-submission.
    Interrupted,
    /// Manually stopped by the user via `Jobs::cancel`. Terminal — never
    /// resumed, unlike `Interrupted`.
    Cancelled,
}

impl JobState {
    /// `jobs.state` column value.
    pub fn as_str(&self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::AwaitingApproval { .. } => "awaiting",
            JobState::Done => "done",
            JobState::Failed { .. } => "failed",
            JobState::Interrupted => "interrupted",
            JobState::Cancelled => "cancelled",
        }
    }

    /// Detail stored in `jobs.checkpoint` alongside `state`, when the state
    /// carries one.
    fn detail(&self) -> Option<&str> {
        match self {
            JobState::AwaitingApproval { step } => Some(step),
            JobState::Failed { error } => Some(error),
            _ => None,
        }
    }

    fn parse(state: &str, detail: Option<String>) -> Result<JobState, JobError> {
        Ok(match state {
            "queued" => JobState::Queued,
            "running" => JobState::Running,
            "awaiting" => JobState::AwaitingApproval {
                step: detail.unwrap_or_default(),
            },
            "done" => JobState::Done,
            "failed" => JobState::Failed {
                error: detail.unwrap_or_default(),
            },
            "interrupted" => JobState::Interrupted,
            "cancelled" => JobState::Cancelled,
            other => {
                return Err(JobError::Corrupt(format!("unknown job state: {other}")));
            }
        })
    }
}

/// One step's current status, as persisted in `jobs.steps_json` — an
/// ordered array reflecting the order steps were first reported.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepState {
    pub name: String,
    pub status: StepStatus,
}

/// A `jobs` row as read back from SQLite.
#[derive(Debug, Clone)]
pub struct JobRecord {
    pub id: JobId,
    pub capability: String,
    pub state: JobState,
    /// Raw `checkpoint` column: current state's detail, or the last recorded
    /// checkpoint for detail-less states.
    pub checkpoint: Option<String>,
    pub log_ref: Option<String>,
    pub actor: Actor,
    pub requires_approval: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub steps: Vec<StepState>,
    /// Human one-liner recorded at submit time, when the handler gave one.
    pub summary: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error("job not found: {0}")]
    NotFound(i64),
    #[error("job {0} is not awaiting approval")]
    NotAwaiting(i64),
    #[error("job {0} is not cancellable (already terminal)")]
    NotCancellable(i64),
    #[error(
        "job {job} is no longer parked at '{expected}' (now at '{actual}'): review the new step before approving it"
    )]
    GateMoved {
        job: i64,
        expected: String,
        actual: String,
    },
    #[error("job runner is not attached to a registry")]
    NotAttached,
    #[error("job runner is shut down")]
    Shutdown,
    #[error("corrupt job row: {0}")]
    Corrupt(String),
    #[error("inventory error: {0}")]
    Inventory(#[from] remotease_inventory::InventoryError),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("io error on job log: {0}")]
    Io(#[from] std::io::Error),
}

/// The `jobs` table. Cheap to clone (wraps the shared pool).
#[derive(Clone)]
pub struct JobStore {
    pool: SqlitePool,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn record_from_row(row: &SqliteRow) -> Result<JobRecord, JobError> {
    let state: String = row.get("state");
    let checkpoint: Option<String> = row.get("checkpoint");
    let actor: String = row.get("actor");
    let steps_json: Option<String> = row.get("steps_json");
    let steps = steps_json
        .and_then(|s| serde_json::from_str::<Vec<StepState>>(&s).ok())
        .unwrap_or_default();
    Ok(JobRecord {
        id: JobId(row.get("id")),
        capability: row.get("capability"),
        state: JobState::parse(&state, checkpoint.clone())?,
        checkpoint,
        log_ref: row.get("log_ref"),
        actor: Actor::parse(&actor)
            .ok_or_else(|| JobError::Corrupt(format!("bad actor: {actor:?}")))?,
        requires_approval: row.get::<i64, _>("requires_approval") != 0,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        steps,
        summary: row.get("summary"),
    })
}

impl JobStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Insert a `queued` row for `meta`. Raw input is never persisted —
    /// only `meta.input_hash`, matching the invoke's audit row so job ↔
    /// audit correlation stays possible without the inputs themselves.
    pub async fn insert(&self, meta: &JobMeta, summary: Option<&str>) -> Result<JobId, JobError> {
        let now = now_unix();
        let row = sqlx::query(
            "INSERT INTO jobs
                 (capability, state, checkpoint, log_ref, actor, requires_approval, input_hash, summary, created_at, updated_at)
             VALUES (?, 'queued', NULL, NULL, ?, ?, ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(&meta.capability)
        .bind(meta.actor.to_string())
        .bind(i64::from(meta.requires_approval))
        .bind(&meta.input_hash)
        .bind(summary)
        .bind(now)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(JobId(row.get("id")))
    }

    pub async fn get(&self, id: JobId) -> Result<JobRecord, JobError> {
        let row = sqlx::query(
            "SELECT id, capability, state, checkpoint, log_ref, actor,
                    requires_approval, created_at, updated_at, steps_json, summary
             FROM jobs WHERE id = ?",
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(JobError::NotFound(id.0))?;
        record_from_row(&row)
    }

    pub async fn list(&self) -> Result<Vec<JobRecord>, JobError> {
        let rows = sqlx::query(
            "SELECT id, capability, state, checkpoint, log_ref, actor,
                    requires_approval, created_at, updated_at, steps_json, summary
             FROM jobs ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(record_from_row).collect()
    }

    /// Transition to `state`. Detail-carrying states (`awaiting`, `failed`)
    /// replace `checkpoint` with their own detail; detail-less states keep
    /// the last recorded checkpoint so an in-flight row stays resumable.
    pub async fn set_state(&self, id: JobId, state: &JobState) -> Result<(), JobError> {
        let n = sqlx::query(
            "UPDATE jobs SET state = ?, checkpoint = COALESCE(?, checkpoint), updated_at = ?
             WHERE id = ?",
        )
        .bind(state.as_str())
        .bind(state.detail())
        .bind(now_unix())
        .bind(id.0)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if n == 0 {
            return Err(JobError::NotFound(id.0));
        }
        Ok(())
    }

    /// Atomically move `awaiting` → `running`, but only while the job is
    /// still parked at `step`. True only for the caller that made the move:
    /// two approvals racing for one gate release it once, and an approval
    /// that was decided for one gate can never release the next one the job
    /// reaches a moment later.
    pub async fn release_if_awaiting(&self, id: JobId, step: &str) -> Result<bool, JobError> {
        let n = sqlx::query(
            "UPDATE jobs SET state = 'running', updated_at = ?
             WHERE id = ? AND state = 'awaiting' AND checkpoint = ?",
        )
        .bind(now_unix())
        .bind(id.0)
        .bind(step)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(n == 1)
    }

    /// Record a reached checkpoint without changing the state column.
    pub async fn set_checkpoint(&self, id: JobId, step: &str) -> Result<(), JobError> {
        let n = sqlx::query("UPDATE jobs SET checkpoint = ?, updated_at = ? WHERE id = ?")
            .bind(step)
            .bind(now_unix())
            .bind(id.0)
            .execute(&self.pool)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(JobError::NotFound(id.0));
        }
        Ok(())
    }

    /// Upsert one step's status into the row's `steps_json` array — read,
    /// update-or-append the named entry, write back. Steps per job are
    /// O(5–10) and this isn't a hot path, so a read-modify-write is the
    /// right amount of machinery (no separate table).
    pub async fn set_step(
        &self,
        id: JobId,
        name: &str,
        status: StepStatus,
    ) -> Result<(), JobError> {
        let row = sqlx::query("SELECT steps_json FROM jobs WHERE id = ?")
            .bind(id.0)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(JobError::NotFound(id.0))?;
        let existing: Option<String> = row.get("steps_json");
        let mut steps: Vec<StepState> = existing
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if let Some(entry) = steps.iter_mut().find(|s| s.name == name) {
            entry.status = status;
        } else {
            steps.push(StepState {
                name: name.to_string(),
                status,
            });
        }
        let encoded = serde_json::to_string(&steps)
            .map_err(|e| JobError::Corrupt(format!("encoding steps_json: {e}")))?;
        sqlx::query("UPDATE jobs SET steps_json = ?, updated_at = ? WHERE id = ?")
            .bind(encoded)
            .bind(now_unix())
            .bind(id.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Point `log_ref` at the job's log file; only the first write sticks.
    pub async fn set_log_ref(&self, id: JobId, log_ref: &str) -> Result<(), JobError> {
        sqlx::query("UPDATE jobs SET log_ref = ? WHERE id = ? AND log_ref IS NULL")
            .bind(log_ref)
            .bind(id.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Boot-time recovery: every in-flight row becomes `interrupted`. The
    /// `checkpoint` column is deliberately left untouched so the row keeps
    /// where it can resume from. Returns the ids that were moved.
    pub async fn interrupt_inflight(&self) -> Result<Vec<JobId>, JobError> {
        let rows = sqlx::query(
            "UPDATE jobs SET state = 'interrupted', updated_at = ?
             WHERE state IN ('queued', 'running', 'awaiting')
             RETURNING id",
        )
        .bind(now_unix())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| JobId(r.get("id"))).collect())
    }
}

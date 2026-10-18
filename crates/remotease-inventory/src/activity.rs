//! Activity — what happened, in a form a person can read.
//!
//! Two sources: the registry's `audit` table (one hash-only row per
//! capability call) and `audit_notes`, a short summary the operator agent
//! writes when it finishes a task. Notes are untrusted agent text, so the
//! store sanitises and caps them, keeps only the newest
//! [`NOTES_KEEP`] rows, and links only jobs the same actor submitted.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sqlx::{Row, SqlitePool};

use crate::{Inventory, InventoryError, Result};

/// Notes kept; older ones are pruned on insert.
pub const NOTES_KEEP: i64 = 2000;
const SUMMARY_MAX: usize = 1000;
const JOBS_MAX: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivityNote {
    pub id: i64,
    pub ts: i64,
    /// `human` | `agent:<session>`.
    pub actor: String,
    pub summary: String,
    pub job_ids: Vec<i64>,
    /// `done` | `partial` | `blocked`.
    pub outcome: String,
}

/// One `audit` row — never the input, only its hash's existence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditCall {
    pub id: i64,
    pub ts: i64,
    pub actor: String,
    pub capability: String,
    /// `ok` | `error:<code>`.
    pub outcome: String,
}

fn clean(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control() || *c == '\n')
        .collect();
    s.trim().chars().take(SUMMARY_MAX).collect()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct ActivityStore {
    pool: SqlitePool,
}

impl ActivityStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Record a task summary for `actor`. Job ids that do not exist, or
    /// that a different actor submitted, are dropped silently — an agent
    /// can only point at its own work.
    pub async fn add_note(
        &self,
        actor: &str,
        summary: &str,
        job_ids: &[i64],
        outcome: &str,
    ) -> Result<ActivityNote> {
        let summary = clean(summary);
        if summary.is_empty() {
            return Err(InventoryError::InvalidEntry(
                "summary must not be empty".to_string(),
            ));
        }
        if !matches!(outcome, "done" | "partial" | "blocked") {
            return Err(InventoryError::InvalidEntry(format!(
                "outcome {outcome:?} must be done, partial or blocked"
            )));
        }
        let mut linked = Vec::new();
        for &id in job_ids.iter().take(JOBS_MAX) {
            if linked.contains(&id) {
                continue;
            }
            let owner: Option<(String,)> = sqlx::query_as("SELECT actor FROM jobs WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
            if owner.is_some_and(|(a,)| actor == "human" || a == actor) {
                linked.push(id);
            }
        }

        // IMMEDIATE: this transaction reads and then writes. A deferred BEGIN
        // would fail with "database is locked" (busy_timeout doesn't cover a
        // read->write upgrade) whenever another connection committed in
        // between; IMMEDIATE takes the write lock up front and waits for it.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let ts = now();
        let id = sqlx::query(
            "INSERT INTO audit_notes (ts, actor, summary, job_ids, outcome) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(ts)
        .bind(actor)
        .bind(&summary)
        .bind(serde_json::to_string(&linked)?)
        .bind(outcome)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        sqlx::query(
            "DELETE FROM audit_notes WHERE id NOT IN
               (SELECT id FROM audit_notes ORDER BY id DESC LIMIT ?)",
        )
        .bind(NOTES_KEEP)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ActivityNote {
            id,
            ts,
            actor: actor.to_string(),
            summary,
            job_ids: linked,
            outcome: outcome.to_string(),
        })
    }

    /// Newest notes first, optionally for one actor.
    pub async fn notes(&self, limit: i64, actor: Option<&str>) -> Result<Vec<ActivityNote>> {
        let rows = sqlx::query(
            "SELECT id, ts, actor, summary, job_ids, outcome FROM audit_notes
             WHERE (?1 IS NULL OR actor = ?1) ORDER BY ts DESC, id DESC LIMIT ?2",
        )
        .bind(actor)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(ActivityNote {
                    id: r.get("id"),
                    ts: r.get("ts"),
                    actor: r.get("actor"),
                    summary: r.get("summary"),
                    job_ids: serde_json::from_str(r.get::<&str, _>("job_ids"))?,
                    outcome: r.get("outcome"),
                })
            })
            .collect()
    }

    /// Newest capability calls first, optionally for one actor. `skip`
    /// hides capabilities that would only show the reader reading
    /// (the Activity page's own `audit.list` polls).
    pub async fn calls(
        &self,
        limit: i64,
        actor: Option<&str>,
        skip: &str,
    ) -> Result<Vec<AuditCall>> {
        let rows = sqlx::query(
            "SELECT id, ts, actor, capability, outcome FROM audit
             WHERE (?1 IS NULL OR actor = ?1) AND capability != ?2
             ORDER BY ts DESC, id DESC LIMIT ?3",
        )
        .bind(actor)
        .bind(skip)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| AuditCall {
                id: r.get("id"),
                ts: r.get("ts"),
                actor: r.get("actor"),
                capability: r.get("capability"),
                outcome: r.get("outcome"),
            })
            .collect())
    }
}

impl Inventory {
    /// Activity notes + audit reader on this inventory's pool.
    pub fn activity(&self) -> ActivityStore {
        ActivityStore::new(self.pool().clone())
    }
}

//! `backlog` — missing-capability suggestions recorded by the operator
//! agent (or a person) so the user can export them to the Remotease team.
//!
//! Everything written here is **untrusted text**: the agent composes it.
//! The store therefore trims, strips control characters, caps lengths and
//! bounds the table size, so a looping agent cannot flood the database
//! and nothing structural (newlines, escapes) reaches exports.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};

use crate::{Inventory, InventoryError, Result};

/// Hard cap on stored suggestions — a flooding agent hits this, not the disk.
pub const BACKLOG_MAX_ROWS: i64 = 500;
const TITLE_MAX: usize = 120;
const TEXT_MAX: usize = 2000;
const TRIED_MAX: usize = 20;
const TRIED_ITEM_MAX: usize = 80;

/// Lifecycle of a suggestion: `open → exported → done | wontfix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BacklogStatus {
    Open,
    Exported,
    Done,
    Wontfix,
}

impl BacklogStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Exported => "exported",
            Self::Done => "done",
            Self::Wontfix => "wontfix",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "open" => Ok(Self::Open),
            "exported" => Ok(Self::Exported),
            "done" => Ok(Self::Done),
            "wontfix" => Ok(Self::Wontfix),
            other => Err(InventoryError::InvalidEntry(format!(
                "unknown status {other:?} (open | exported | done | wontfix)"
            ))),
        }
    }
}

/// What a caller proposes. Raw, unsanitised — [`BacklogStore::suggest`]
/// cleans it.
#[derive(Debug, Clone)]
pub struct NewBacklogEntry {
    /// Who recorded it: the shell session id for an agent, `human` otherwise.
    pub session: String,
    pub title: String,
    pub goal: String,
    pub why_missing: String,
    /// Capability names the agent considered before giving up.
    pub tried: Vec<String>,
    /// `low | medium | high`.
    pub priority: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BacklogEntry {
    pub id: i64,
    pub ts: i64,
    pub session: String,
    pub title: String,
    pub goal: String,
    pub why_missing: String,
    pub tried: Vec<String>,
    pub priority: Option<String>,
    pub status: BacklogStatus,
    pub note: Option<String>,
    /// How many times this same suggestion was recorded.
    pub seen: i64,
}

/// Trim, drop control characters (keeping `\n` in long text), cap length.
fn clean(s: &str, max: usize, keep_newlines: bool) -> String {
    let filtered: String = s
        .chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control() || (keep_newlines && *c == '\n'))
        .collect();
    filtered.trim().chars().take(max).collect()
}

fn entry_from_row(row: &SqliteRow) -> Result<BacklogEntry> {
    let tried: String = row.get("tried");
    Ok(BacklogEntry {
        id: row.get("id"),
        ts: row.get("ts"),
        session: row.get("session"),
        title: row.get("title"),
        goal: row.get("goal"),
        why_missing: row.get("why_missing"),
        tried: serde_json::from_str(&tried)?,
        priority: row.get("priority"),
        status: BacklogStatus::parse(row.get::<String, _>("status").as_str())
            .map_err(|e| InventoryError::Corrupt(e.to_string()))?,
        note: row.get("note"),
        seen: row.get("seen"),
    })
}

const COLS: &str = "id, ts, session, title, goal, why_missing, tried, priority, status, note, seen";

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// CRUD over `backlog`. Cheap to clone (the pool is an `Arc`).
#[derive(Clone)]
pub struct BacklogStore {
    pool: SqlitePool,
}

impl BacklogStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Record a suggestion. A title that already exists (case-insensitive)
    /// bumps its `seen` counter and returns the existing row with
    /// `created = false`; the first write wins on wording.
    pub async fn suggest(&self, new: &NewBacklogEntry) -> Result<(BacklogEntry, bool)> {
        let title = clean(&new.title, TITLE_MAX, false);
        let goal = clean(&new.goal, TEXT_MAX, true);
        let why = clean(&new.why_missing, TEXT_MAX, true);
        if title.is_empty() || goal.is_empty() || why.is_empty() {
            return Err(InventoryError::InvalidEntry(
                "title, goal and why_missing must not be empty".to_string(),
            ));
        }
        let priority = match new.priority.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(p @ ("low" | "medium" | "high")) => Some(p.to_string()),
            Some(other) => {
                return Err(InventoryError::InvalidEntry(format!(
                    "priority {other:?} must be low, medium or high"
                )));
            }
        };
        let tried: Vec<String> = new
            .tried
            .iter()
            .map(|t| clean(t, TRIED_ITEM_MAX, false))
            .filter(|t| !t.is_empty())
            .take(TRIED_MAX)
            .collect();
        let session = clean(&new.session, 64, false);

        // IMMEDIATE: this transaction reads and then writes. A deferred BEGIN
        // would fail with "database is locked" (busy_timeout doesn't cover a
        // read->write upgrade) whenever another connection committed in
        // between; IMMEDIATE takes the write lock up front and waits for it.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(row) = sqlx::query(&format!("SELECT {COLS} FROM backlog WHERE title = ?"))
            .bind(&title)
            .fetch_optional(&mut *tx)
            .await?
        {
            let id: i64 = row.get("id");
            sqlx::query("UPDATE backlog SET seen = seen + 1 WHERE id = ?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            let row = sqlx::query(&format!("SELECT {COLS} FROM backlog WHERE id = ?"))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok((entry_from_row(&row)?, false));
        }
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM backlog")
            .fetch_one(&mut *tx)
            .await?;
        if count >= BACKLOG_MAX_ROWS {
            return Err(InventoryError::InvalidEntry(format!(
                "backlog is full ({BACKLOG_MAX_ROWS} entries) — export and clear some first"
            )));
        }
        let id = sqlx::query(
            "INSERT INTO backlog (ts, session, title, goal, why_missing, tried, priority)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(now())
        .bind(&session)
        .bind(&title)
        .bind(&goal)
        .bind(&why)
        .bind(serde_json::to_string(&tried)?)
        .bind(&priority)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        let row = sqlx::query(&format!("SELECT {COLS} FROM backlog WHERE id = ?"))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((entry_from_row(&row)?, true))
    }

    /// Newest first; `status` filters when present.
    pub async fn list(&self, status: Option<BacklogStatus>) -> Result<Vec<BacklogEntry>> {
        let rows = match status {
            Some(s) => {
                sqlx::query(&format!(
                    "SELECT {COLS} FROM backlog WHERE status = ? ORDER BY ts DESC, id DESC"
                ))
                .bind(s.as_str())
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(&format!(
                    "SELECT {COLS} FROM backlog ORDER BY ts DESC, id DESC"
                ))
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.iter().map(entry_from_row).collect()
    }

    /// Set a suggestion's status (and optionally its note). `Ok(None)`
    /// when `id` does not exist.
    pub async fn update(
        &self,
        id: i64,
        status: BacklogStatus,
        note: Option<&str>,
    ) -> Result<Option<BacklogEntry>> {
        let note = note
            .map(|n| clean(n, TEXT_MAX, true))
            .filter(|n| !n.is_empty());
        let res =
            sqlx::query("UPDATE backlog SET status = ?, note = COALESCE(?, note) WHERE id = ?")
                .bind(status.as_str())
                .bind(note)
                .bind(id)
                .execute(&self.pool)
                .await?;
        if res.rows_affected() == 0 {
            return Ok(None);
        }
        let row = sqlx::query(&format!("SELECT {COLS} FROM backlog WHERE id = ?"))
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        Ok(Some(entry_from_row(&row)?))
    }

    /// The entries to hand to the dev team: `ids` when given, otherwise
    /// every `open` or `exported` row. Rows that were `open` flip to
    /// `exported` so the UI shows what has already gone out.
    pub async fn export(&self, ids: Option<&[i64]>) -> Result<Vec<BacklogEntry>> {
        // IMMEDIATE: this transaction reads and then writes. A deferred BEGIN
        // would fail with "database is locked" (busy_timeout doesn't cover a
        // read->write upgrade) whenever another connection committed in
        // between; IMMEDIATE takes the write lock up front and waits for it.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM backlog WHERE status IN ('open', 'exported') ORDER BY id"
        ))
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::new();
        for row in &rows {
            let mut e = entry_from_row(row)?;
            if ids.is_some_and(|ids| !ids.contains(&e.id)) {
                continue;
            }
            if e.status == BacklogStatus::Open {
                sqlx::query("UPDATE backlog SET status = 'exported' WHERE id = ?")
                    .bind(e.id)
                    .execute(&mut *tx)
                    .await?;
                e.status = BacklogStatus::Exported;
            }
            out.push(e);
        }
        tx.commit().await?;
        Ok(out)
    }
}

impl Inventory {
    /// The backlog store on this inventory's pool.
    pub fn backlog(&self) -> BacklogStore {
        BacklogStore::new(self.pool().clone())
    }
}

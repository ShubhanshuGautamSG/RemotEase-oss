//! `shell_history` — metadata of agent shells started from Remotease, so
//! the Terminal page can list recent sessions and reopen one. Holds the
//! setup (cli, directory, box, operator flag) only, never terminal output.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};

use crate::{Inventory, InventoryError, Result};

/// Newest rows kept; older ones are pruned on every `record`.
pub const SHELL_HISTORY_MAX_ROWS: usize = 200;
const NAME_MAX_CHARS: usize = 80;
const CWD_MAX_CHARS: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellHistoryEntry {
    pub id: i64,
    pub name: String,
    pub cli: String,
    pub cwd: Option<String>,
    pub vps_id: Option<i64>,
    pub operator: bool,
    pub created_at: i64,
    pub last_opened_at: i64,
    pub ended_at: Option<i64>,
}

/// What a caller proposes; the store sanitises and bounds it.
#[derive(Debug, Clone)]
pub struct NewShellHistory {
    pub name: String,
    pub cli: String,
    pub cwd: Option<String>,
    pub vps_id: Option<i64>,
    pub operator: bool,
}

fn clean(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(max + 64)
        .collect::<String>()
        .trim()
        .chars()
        .take(max)
        .collect()
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn from_row(r: &SqliteRow) -> ShellHistoryEntry {
    ShellHistoryEntry {
        id: r.get("id"),
        name: r.get("name"),
        cli: r.get("cli"),
        cwd: r.get("cwd"),
        vps_id: r.get("vps_id"),
        operator: r.get::<i64, _>("operator") != 0,
        created_at: r.get("created_at"),
        last_opened_at: r.get("last_opened_at"),
        ended_at: r.get("ended_at"),
    }
}

#[derive(Clone)]
pub struct ShellHistoryStore {
    pool: SqlitePool,
}

impl ShellHistoryStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn record(&self, new: &NewShellHistory) -> Result<ShellHistoryEntry> {
        let name = clean(&new.name, NAME_MAX_CHARS);
        if name.is_empty() {
            return Err(InventoryError::InvalidEntry("session name is empty".into()));
        }
        let cli = clean(&new.cli, 32);
        let cwd = new
            .cwd
            .as_deref()
            .map(|c| clean(c, CWD_MAX_CHARS))
            .filter(|c| !c.is_empty());
        let ts = now();
        let id = sqlx::query(
            "INSERT INTO shell_history (name, cli, cwd, vps_id, operator, created_at, last_opened_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&name)
        .bind(&cli)
        .bind(&cwd)
        .bind(new.vps_id)
        .bind(new.operator as i64)
        .bind(ts)
        .bind(ts)
        .execute(&self.pool)
        .await?
        .last_insert_rowid();
        sqlx::query(
            "DELETE FROM shell_history WHERE id NOT IN
             (SELECT id FROM shell_history ORDER BY last_opened_at DESC, id DESC LIMIT ?)",
        )
        .bind(SHELL_HISTORY_MAX_ROWS as i64)
        .execute(&self.pool)
        .await?;
        Ok(self.get(id).await?.expect("row just inserted"))
    }

    pub async fn get(&self, id: i64) -> Result<Option<ShellHistoryEntry>> {
        Ok(sqlx::query("SELECT * FROM shell_history WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| from_row(&r)))
    }

    /// Newest first.
    pub async fn list(&self) -> Result<Vec<ShellHistoryEntry>> {
        Ok(
            sqlx::query("SELECT * FROM shell_history ORDER BY last_opened_at DESC, id DESC")
                .fetch_all(&self.pool)
                .await?
                .iter()
                .map(from_row)
                .collect(),
        )
    }

    pub async fn rename(&self, id: i64, name: &str) -> Result<bool> {
        let name = clean(name, NAME_MAX_CHARS);
        if name.is_empty() {
            return Err(InventoryError::InvalidEntry("session name is empty".into()));
        }
        Ok(
            sqlx::query("UPDATE shell_history SET name = ? WHERE id = ?")
                .bind(name)
                .bind(id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0,
        )
    }

    pub async fn mark_ended(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE shell_history SET ended_at = ? WHERE id = ? AND ended_at IS NULL")
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Mark the session as (re)opened now: clears `ended_at`.
    pub async fn touch(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE shell_history SET last_opened_at = ?, ended_at = NULL WHERE id = ?")
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete(&self, id: i64) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM shell_history WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }
}

impl Inventory {
    /// The shell-history store on this inventory's pool.
    pub fn shell_history(&self) -> ShellHistoryStore {
        ShellHistoryStore::new(self.pool().clone())
    }
}

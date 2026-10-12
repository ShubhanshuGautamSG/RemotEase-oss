//! `passkeys`: the public keys allowed to approve destructive jobs.
//!
//! Storage only. Verification lives in `remotease-web::webauthn` and the
//! policy (when a passkey is required, who may add or remove one) in the
//! web routes. Rows hold public keys and counters, nothing secret.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};

use crate::{Inventory, InventoryError, Result};

const LABEL_MAX: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Passkey {
    pub id: i64,
    #[serde(skip)]
    pub credential_id: Vec<u8>,
    #[serde(skip)]
    pub cose_key: Vec<u8>,
    pub algorithm: i64,
    #[serde(skip)]
    pub sign_count: u32,
    pub label: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn from_row(row: &SqliteRow) -> Passkey {
    Passkey {
        id: row.get("id"),
        credential_id: row.get("credential_id"),
        cose_key: row.get("cose_key"),
        algorithm: row.get("algorithm"),
        sign_count: u32::try_from(row.get::<i64, _>("sign_count")).unwrap_or(u32::MAX),
        label: row.get("label"),
        created_at: row.get("created_at"),
        last_used_at: row.get("last_used_at"),
    }
}

const COLS: &str =
    "id, credential_id, cose_key, algorithm, sign_count, label, created_at, last_used_at";

#[derive(Clone)]
pub struct PasskeyStore {
    pool: SqlitePool,
}

impl PasskeyStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn count(&self) -> Result<i64> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM passkeys")
            .fetch_one(&self.pool)
            .await?;
        Ok(n)
    }

    pub async fn list(&self) -> Result<Vec<Passkey>> {
        let rows = sqlx::query(&format!("SELECT {COLS} FROM passkeys ORDER BY id"))
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(from_row).collect())
    }

    pub async fn by_credential_id(&self, credential_id: &[u8]) -> Result<Option<Passkey>> {
        let row = sqlx::query(&format!(
            "SELECT {COLS} FROM passkeys WHERE credential_id = ?"
        ))
        .bind(credential_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(from_row))
    }

    /// Store a verified credential. The label is trimmed, stripped of
    /// control characters and capped; a duplicate credential id is refused.
    pub async fn add(
        &self,
        credential_id: &[u8],
        cose_key: &[u8],
        algorithm: i64,
        sign_count: u32,
        label: &str,
    ) -> Result<Passkey> {
        let label: String = label
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .chars()
            .take(LABEL_MAX)
            .collect();
        let label = if label.is_empty() {
            "Passkey".to_string()
        } else {
            label
        };
        if self.by_credential_id(credential_id).await?.is_some() {
            return Err(InventoryError::InvalidEntry(
                "this passkey is already registered".into(),
            ));
        }
        let id = sqlx::query(
            "INSERT INTO passkeys (credential_id, cose_key, algorithm, sign_count, label, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(credential_id)
        .bind(cose_key)
        .bind(algorithm)
        .bind(i64::from(sign_count))
        .bind(&label)
        .bind(now())
        .execute(&self.pool)
        .await?
        .last_insert_rowid();
        let row = sqlx::query(&format!("SELECT {COLS} FROM passkeys WHERE id = ?"))
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        Ok(from_row(&row))
    }

    /// Record a successful use: new counter + timestamp.
    pub async fn record_use(&self, id: i64, sign_count: u32) -> Result<()> {
        sqlx::query("UPDATE passkeys SET sign_count = ?, last_used_at = ? WHERE id = ?")
            .bind(i64::from(sign_count))
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn remove(&self, id: i64) -> Result<bool> {
        let res = sqlx::query("DELETE FROM passkeys WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }
}

impl Inventory {
    /// Passkeys allowed to approve destructive jobs.
    pub fn passkeys(&self) -> PasskeyStore {
        PasskeyStore::new(self.pool().clone())
    }
}

use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::{Row, SqlitePool};

use crate::Result;

/// Key/value store scoped to one app id. Values are stored as JSON text;
/// keys under one `app_id` are invisible to every other app.
pub struct AppKv {
    pool: SqlitePool,
    app_id: String,
}

impl AppKv {
    pub(crate) fn new(pool: SqlitePool, app_id: &str) -> Self {
        Self {
            pool,
            app_id: app_id.to_string(),
        }
    }

    /// Store `value` under `key`, replacing any existing value.
    pub async fn set<V: Serialize>(&self, key: &str, value: V) -> Result<()> {
        let json = serde_json::to_string(&value)?;
        sqlx::query(
            "INSERT INTO app_kv (app_id, \"key\", value) VALUES (?, ?, ?)
             ON CONFLICT (app_id, \"key\") DO UPDATE SET value = excluded.value",
        )
        .bind(&self.app_id)
        .bind(key)
        .bind(json)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Read `key` for this app, or `None` if unset.
    pub async fn get<V: DeserializeOwned>(&self, key: &str) -> Result<Option<V>> {
        let row = sqlx::query("SELECT value FROM app_kv WHERE app_id = ? AND \"key\" = ?")
            .bind(&self.app_id)
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(None),
            Some(row) => {
                let json: String = row.get("value");
                Ok(Some(serde_json::from_str(&json)?))
            }
        }
    }

    /// Every key stored for this app, in key order.
    pub async fn list(&self) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT \"key\" FROM app_kv WHERE app_id = ? ORDER BY \"key\"")
            .bind(&self.app_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(|r| r.get("key")).collect())
    }

    /// Remove `key` for this app. Deleting a missing key is a no-op.
    pub async fn delete(&self, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM app_kv WHERE app_id = ? AND \"key\" = ?")
            .bind(&self.app_id)
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

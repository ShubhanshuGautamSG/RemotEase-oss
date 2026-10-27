//! Per-OS-user SSH credential overrides for a VPS. A VPS always has a
//! box-level identity (`Vps.ssh_user`/`key_ref`/`password_ref`); rows here
//! let a *different* OS user authenticate directly instead of via sudo.

use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use remotease_secrets::SecretRef;

use crate::vps::now_unix;
use crate::{Inventory, InventoryError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpsUserCredential {
    pub id: i64,
    pub vps_id: i64,
    pub os_user: String,
    pub key_ref: Option<SecretRef>,
    pub password_ref: Option<SecretRef>,
    pub created_at: i64,
}

fn row_to_cred(row: &SqliteRow) -> VpsUserCredential {
    let opt_ref =
        |col: &str| -> Option<SecretRef> { row.get::<Option<String>, _>(col).map(SecretRef) };
    VpsUserCredential {
        id: row.get("id"),
        vps_id: row.get("vps_id"),
        os_user: row.get("os_user"),
        key_ref: opt_ref("key_ref"),
        password_ref: opt_ref("password_ref"),
        created_at: row.get("created_at"),
    }
}

const COLS: &str = "id, vps_id, os_user, key_ref, password_ref, created_at";

impl Inventory {
    /// Insert or replace the credential for `(vps_id, os_user)`.
    pub async fn put_user_credential(
        &self,
        vps_id: i64,
        os_user: &str,
        key_ref: Option<&SecretRef>,
        password_ref: Option<&SecretRef>,
    ) -> Result<VpsUserCredential> {
        self.get_vps(vps_id).await?; // 404s if the VPS doesn't exist
        let now = now_unix();
        let row = sqlx::query(
            "INSERT INTO vps_user_credentials (vps_id, os_user, key_ref, password_ref, created_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(vps_id, os_user) DO UPDATE SET
                key_ref = excluded.key_ref,
                password_ref = excluded.password_ref,
                created_at = excluded.created_at
             RETURNING id, vps_id, os_user, key_ref, password_ref, created_at",
        )
        .bind(vps_id)
        .bind(os_user)
        .bind(key_ref.map(|r| r.0.clone()))
        .bind(password_ref.map(|r| r.0.clone()))
        .bind(now)
        .fetch_one(self.pool())
        .await?;
        Ok(row_to_cred(&row))
    }

    pub async fn list_user_credentials(&self, vps_id: i64) -> Result<Vec<VpsUserCredential>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM vps_user_credentials WHERE vps_id = ? ORDER BY os_user"
        ))
        .bind(vps_id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_cred).collect())
    }

    pub async fn get_user_credential(
        &self,
        vps_id: i64,
        os_user: &str,
    ) -> Result<Option<VpsUserCredential>> {
        let row = sqlx::query(&format!(
            "SELECT {COLS} FROM vps_user_credentials WHERE vps_id = ? AND os_user = ?"
        ))
        .bind(vps_id)
        .bind(os_user)
        .fetch_optional(self.pool())
        .await?;
        Ok(row.map(|r| row_to_cred(&r)))
    }

    pub async fn remove_user_credential(&self, vps_id: i64, os_user: &str) -> Result<()> {
        let n = sqlx::query("DELETE FROM vps_user_credentials WHERE vps_id = ? AND os_user = ?")
            .bind(vps_id)
            .bind(os_user)
            .execute(self.pool())
            .await?
            .rows_affected();
        if n == 0 {
            return Err(InventoryError::NotFound(vps_id));
        }
        Ok(())
    }
}

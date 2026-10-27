use std::net::IpAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use remotease_secrets::SecretRef;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::{Inventory, Result};

#[derive(Debug, thiserror::Error)]
pub enum InventoryError {
    #[error("vps not found: {0}")]
    NotFound(i64),
    #[error("invalid publisher: {0}")]
    InvalidPublisher(String),
    #[error("invalid entry: {0}")]
    InvalidEntry(String),
    #[error("invalid inventory row: {0}")]
    Corrupt(String),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("io error on inventory database: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Lifecycle status of a VPS, tracked through the golden path
/// (import → probe → harden).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpsStatus {
    Imported,
    Reachable,
    Hardening,
    Hardened,
    Unreachable,
    /// The provider-side server was destroyed (`market.destroy`) — the
    /// row stays for the audit trail but is no longer managed.
    Destroyed,
}

impl VpsStatus {
    fn as_str(self) -> &'static str {
        match self {
            VpsStatus::Imported => "imported",
            VpsStatus::Reachable => "reachable",
            VpsStatus::Hardening => "hardening",
            VpsStatus::Hardened => "hardened",
            VpsStatus::Unreachable => "unreachable",
            VpsStatus::Destroyed => "destroyed",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "imported" => Ok(VpsStatus::Imported),
            "reachable" => Ok(VpsStatus::Reachable),
            "hardening" => Ok(VpsStatus::Hardening),
            "hardened" => Ok(VpsStatus::Hardened),
            "unreachable" => Ok(VpsStatus::Unreachable),
            "destroyed" => Ok(VpsStatus::Destroyed),
            other => Err(InventoryError::Corrupt(format!(
                "unknown vps status: {other}"
            ))),
        }
    }
}

/// Input for [`Inventory::add_vps`].
#[derive(Debug, Clone)]
pub struct NewVps {
    pub name: String,
    pub provider: Option<String>,
    pub ip: IpAddr,
    pub ssh_port: u16,
    pub ssh_user: String,
    /// Opaque ref to an SSH private key in the secrets store — never material.
    pub key_ref: Option<SecretRef>,
    /// Opaque ref to a password in the secrets store — never material.
    pub password_ref: Option<SecretRef>,
    /// Provider-side server id for `market.provision`ed boxes — lets
    /// `market.destroy` map back to this row. None for manual imports.
    pub external_id: Option<String>,
}

/// A managed VPS row. Ref fields are opaque secret references only.
#[derive(Debug, Clone)]
pub struct Vps {
    pub id: i64,
    pub name: String,
    pub provider: Option<String>,
    pub ip: IpAddr,
    pub ssh_port: u16,
    pub ssh_user: String,
    pub key_ref: Option<SecretRef>,
    pub password_ref: Option<SecretRef>,
    /// Pinned SSH host-key fingerprint. A mismatch on connect is a hard error.
    pub host_key_fp: Option<String>,
    /// The pinned host public key in OpenSSH form (`<algo> <base64>`) —
    /// what a managed `UserKnownHostsFile` line is built from.
    pub host_key: Option<String>,
    /// Provider-side server id (`market.provision`ed boxes only).
    pub external_id: Option<String>,
    pub status: VpsStatus,
}

fn vps_from_row(row: &SqliteRow) -> Result<Vps> {
    let ip_str: String = row.get("ip");
    let status_str: String = row.get("status");
    let ssh_port: i64 = row.get("ssh_port");
    let opt_ref =
        |col: &str| -> Option<SecretRef> { row.get::<Option<String>, _>(col).map(SecretRef) };
    Ok(Vps {
        id: row.get("id"),
        name: row.get("name"),
        provider: row.get("provider"),
        ip: ip_str
            .parse()
            .map_err(|e| InventoryError::Corrupt(format!("bad ip {ip_str:?}: {e}")))?,
        ssh_port: u16::try_from(ssh_port)
            .map_err(|_| InventoryError::Corrupt(format!("ssh_port out of range: {ssh_port}")))?,
        ssh_user: row.get("ssh_user"),
        key_ref: opt_ref("key_ref"),
        password_ref: opt_ref("password_ref"),
        host_key_fp: row.get("host_key_fp"),
        host_key: row.get("host_key"),
        external_id: row.get("external_id"),
        status: VpsStatus::parse(&status_str)?,
    })
}

const VPS_COLS: &str = "id, name, provider, ip, ssh_port, ssh_user, key_ref, password_ref, host_key_fp, host_key, external_id, status";

pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

impl Inventory {
    pub async fn add_vps(&self, v: NewVps) -> Result<Vps> {
        let status = VpsStatus::Imported;
        let row = sqlx::query(
            "INSERT INTO vps (name, provider, ip, ssh_port, ssh_user, key_ref, password_ref, external_id, status, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(&v.name)
        .bind(&v.provider)
        .bind(v.ip.to_string())
        .bind(i64::from(v.ssh_port))
        .bind(&v.ssh_user)
        .bind(v.key_ref.as_ref().map(|r| r.0.clone()))
        .bind(v.password_ref.as_ref().map(|r| r.0.clone()))
        .bind(&v.external_id)
        .bind(status.as_str())
        .bind(now_unix())
        .fetch_one(self.pool())
        .await?;
        Ok(Vps {
            id: row.get("id"),
            name: v.name,
            provider: v.provider,
            ip: v.ip,
            ssh_port: v.ssh_port,
            ssh_user: v.ssh_user,
            key_ref: v.key_ref,
            password_ref: v.password_ref,
            host_key_fp: None,
            host_key: None,
            external_id: v.external_id,
            status,
        })
    }

    pub async fn get_vps(&self, id: i64) -> Result<Vps> {
        let row = sqlx::query(&format!("SELECT {VPS_COLS} FROM vps WHERE id = ?"))
            .bind(id)
            .fetch_optional(self.pool())
            .await?
            .ok_or(InventoryError::NotFound(id))?;
        vps_from_row(&row)
    }

    pub async fn list_vps(&self) -> Result<Vec<Vps>> {
        let rows = sqlx::query(&format!("SELECT {VPS_COLS} FROM vps ORDER BY id"))
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(vps_from_row).collect()
    }

    pub async fn set_status(&self, id: i64, s: VpsStatus) -> Result<()> {
        let n = sqlx::query("UPDATE vps SET status = ? WHERE id = ?")
            .bind(s.as_str())
            .bind(id)
            .execute(self.pool())
            .await?
            .rows_affected();
        if n == 0 {
            return Err(InventoryError::NotFound(id));
        }
        Ok(())
    }

    /// Record the pinned host key: fingerprint plus (when known) the
    /// OpenSSH public-key line `ssh` needs for a strict known_hosts
    /// entry. `key: None` keeps the stored line only while the
    /// fingerprint is unchanged — an fp rotation without matching key
    /// material clears `host_key` so a stale line can never pin the
    /// wrong key, and the forward path's probe backfills the new one.
    pub async fn set_host_key(&self, id: i64, fp: &str, key: Option<&str>) -> Result<()> {
        let n = sqlx::query(
            "UPDATE vps SET host_key_fp = ?, \
             host_key = CASE WHEN host_key_fp = ? THEN COALESCE(?, host_key) ELSE ? END \
             WHERE id = ?",
        )
        .bind(fp)
        .bind(fp)
        .bind(key)
        .bind(key)
        .bind(id)
        .execute(self.pool())
        .await?
        .rows_affected();
        if n == 0 {
            return Err(InventoryError::NotFound(id));
        }
        Ok(())
    }

    /// Replace the SSH access path: the login user and the credential
    /// refs used to authenticate. Each ref is a patch slot — `None` clears
    /// the column, `Some` sets it. Hardening jobs use this to flip a box
    /// to its new deploy+key identity — and to flip it back when the new
    /// login fails verification, leaving the box reachable on its old path.
    pub async fn set_credentials(
        &self,
        id: i64,
        ssh_user: &str,
        key_ref: Option<&SecretRef>,
        password_ref: Option<&SecretRef>,
    ) -> Result<()> {
        let n =
            sqlx::query("UPDATE vps SET ssh_user = ?, key_ref = ?, password_ref = ? WHERE id = ?")
                .bind(ssh_user)
                .bind(key_ref.map(|r| r.0.clone()))
                .bind(password_ref.map(|r| r.0.clone()))
                .bind(id)
                .execute(self.pool())
                .await?
                .rows_affected();
        if n == 0 {
            return Err(InventoryError::NotFound(id));
        }
        Ok(())
    }

    /// Shared connection pool. Sibling crates (`remotease-jobs`,
    /// `remotease-registry`) read and write their own tables on it.
    pub fn pool(&self) -> &sqlx::SqlitePool {
        &self.pool
    }
}

//! `plugin_consents` — the recorded half of the plugin trust model.
//!
//! A row means a human approved one plugin's `required_caps` for exactly
//! one capsule of wasm bytes: the trust key is `(plugin_id,
//! wasm_sha256)`, so an upgraded or tampered `.wasm` under the same id
//! and version is unconsented until a human approves it again.
//!
//! The store only records decisions; the gate that enforces them lives in
//! `remotease-core`'s plugin manager. `granted_by` stores the actor
//! string for audit context — `plugin.consent` itself is `human_only`,
//! so in practice this is always `human`.

use std::fmt::Write as _;
use std::path::Path;

use sha2::{Digest, Sha256};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};

use crate::{Inventory, InventoryError, Result};

/// One consent row: the wasm digest and required_caps a human approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConsent {
    pub plugin_id: String,
    /// Lowercase hex SHA-256 of the `.wasm` file at grant time.
    pub wasm_sha256: String,
    /// JSON array of the `required_caps` the grant covered.
    pub caps_json: String,
    /// Unix seconds.
    pub granted_at: i64,
    /// Actor string (`human` | `agent:<id>`) recorded at grant time —
    /// for a tombstone row, the revoker.
    pub granted_by: String,
    /// Tombstone flag: consent was withdrawn (covers plugins whose
    /// empty `required_caps` never held a grant). A later `grant` clears
    /// it; the gate denies activation while set.
    pub revoked: bool,
}

fn consent_from_row(row: &SqliteRow) -> PluginConsent {
    PluginConsent {
        plugin_id: row.get("plugin_id"),
        wasm_sha256: row.get("wasm_sha256"),
        caps_json: row.get("caps_json"),
        granted_at: row.get("granted_at"),
        granted_by: row.get("granted_by"),
        revoked: row.get::<i64, _>("revoked") != 0,
    }
}

/// CRUD over `plugin_consents`. Cheap to clone (the pool is an `Arc`).
#[derive(Clone)]
pub struct PluginConsentStore {
    pool: SqlitePool,
}

impl PluginConsentStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// The consent row for `plugin_id`, or `None` when none was granted
    /// (and no tombstone was left by a revoke).
    pub async fn get(&self, plugin_id: &str) -> Result<Option<PluginConsent>> {
        let row = sqlx::query(
            "SELECT plugin_id, wasm_sha256, caps_json, granted_at, granted_by, revoked
             FROM plugin_consents WHERE plugin_id = ?",
        )
        .bind(plugin_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(consent_from_row))
    }

    /// Record (or replace) a grant. Re-granting under the same plugin id
    /// overwrites the row wholesale and clears any tombstone — the new
    /// digest and caps are the truth going forward.
    pub async fn grant(&self, consent: &PluginConsent) -> Result<()> {
        sqlx::query(
            "INSERT INTO plugin_consents
                (plugin_id, wasm_sha256, caps_json, granted_at, granted_by, revoked)
             VALUES (?, ?, ?, ?, ?, 0)
             ON CONFLICT (plugin_id) DO UPDATE SET
                wasm_sha256 = excluded.wasm_sha256,
                caps_json = excluded.caps_json,
                granted_at = excluded.granted_at,
                granted_by = excluded.granted_by,
                revoked = 0",
        )
        .bind(&consent.plugin_id)
        .bind(&consent.wasm_sha256)
        .bind(&consent.caps_json)
        .bind(consent.granted_at)
        .bind(&consent.granted_by)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Mark `plugin_id` revoked — a durable tombstone the gate reads as
    /// deny until a fresh `grant` clears it. This is an upsert, not a
    /// delete: a plugin whose empty `required_caps` never held a grant
    /// still needs a durable record that a human withdrew it, otherwise
    /// the next rescan would re-activate it. A missing row is created
    /// with placeholder digest/caps (`''`/`'[]'`), so revoke is
    /// idempotent and every shutdown/revoke path can call it freely.
    /// `revoked_by` is the actor string recorded on a fresh tombstone.
    pub async fn revoke(&self, plugin_id: &str, revoked_by: &str, at: i64) -> Result<()> {
        sqlx::query(
            "INSERT INTO plugin_consents
                (plugin_id, wasm_sha256, caps_json, granted_at, granted_by, revoked)
             VALUES (?, '', '[]', ?, ?, 1)
             ON CONFLICT (plugin_id) DO UPDATE SET revoked = 1",
        )
        .bind(plugin_id)
        .bind(at)
        .bind(revoked_by)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Every consent row, ordered by plugin id for stable reporting.
    pub async fn list(&self) -> Result<Vec<PluginConsent>> {
        let rows = sqlx::query(
            "SELECT plugin_id, wasm_sha256, caps_json, granted_at, granted_by, revoked
             FROM plugin_consents ORDER BY plugin_id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(consent_from_row).collect())
    }
}

impl Inventory {
    /// The consent store on this inventory's pool — the same database
    /// every other platform table lives in.
    pub fn plugin_consents(&self) -> PluginConsentStore {
        PluginConsentStore::new(self.pool().clone())
    }
}

impl PluginConsentStore {
    /// The sibling publisher trust store on the same pool — signature
    /// verification needs only the consent store handle the plugin
    /// manager already carries.
    pub fn publishers(&self) -> crate::PublisherStore {
        crate::PublisherStore::new(self.pool.clone())
    }
}

/// Lowercase hex SHA-256 of `bytes` — the digest `wasm_sha256` reports
/// for a file. Callers that already hold the bytes (a scan that also
/// verifies a signature over them) hash without a second read.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Lowercase hex SHA-256 of the file at `path` — the content half of the
/// `(plugin_id, wasm_sha256)` trust key. Sync: plugin `.wasm` files are
/// small and this runs on boot/consent paths, not per-request.
pub fn wasm_sha256(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).map_err(InventoryError::Io)?;
    Ok(sha256_hex(&bytes))
}

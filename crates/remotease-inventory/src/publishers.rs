//! `publishers` — the public-key trust root for plugin signatures.
//!
//! A row means a human trusted `name`'s ed25519 verifying key: a
//! `<name>.wasm.sig` sidecar claiming that publisher verifies only
//! against the stored `pubkey`. The store is user-managed — signature
//! verification fails closed against it: a signature naming a publisher
//! with no row can never verify, and verification NEVER grants reach
//! (a verified signature attests author identity only; the consent gate
//! in `remotease-core` still decides activation).
//!
//! `pubkey` is base64 of the 32-byte verifying key — the same encoding
//! `remotease plugins keygen` prints and `plugins trust add` accepts.
//! Like `plugin_consents`, this store only records decisions; the gate
//! lives in `remotease-core`'s plugin manager.
//!
//! Writes are validated at the store boundary: a name that cannot
//! round-trip through the `<publisher>:<sig>` wire format, or a `pubkey`
//! that is not a real ed25519 verifying key, is refused rather than
//! persisted — the trust root must never hold rows the verifier cannot
//! use.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Serialize;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};

use crate::{Inventory, InventoryError, Result};

/// One publisher row: a trusted signing identity for plugin `.sig`
/// sidecars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Publisher {
    /// Publisher name — also the name a `.sig` line claims
    /// (`<publisher>:<base64-sig>`).
    pub name: String,
    /// Base64 of the 32-byte ed25519 verifying key.
    pub pubkey: String,
    /// Actor string recorded at add time (`human` from the CLI).
    pub added_by: Option<String>,
    /// Unix seconds.
    pub added_at: Option<i64>,
}

fn publisher_from_row(row: &SqliteRow) -> Publisher {
    Publisher {
        name: row.get("name"),
        pubkey: row.get("pubkey"),
        added_by: row.get("added_by"),
        added_at: row.get("added_at"),
    }
}

/// The name rule every writer enforces: a publisher name travels
/// verbatim in the `<publisher>:<base64-sig>` sidecar, so it must be
/// non-blank, already trimmed, and free of ':' (the field separator) —
/// anything else can never round-trip through sidecar parsing.
pub fn validate_publisher_name(name: &str) -> Result<()> {
    if name.is_empty() || name.trim() != name {
        return Err(InventoryError::InvalidPublisher(
            "name must be non-empty and trimmed".to_string(),
        ));
    }
    if name.contains(':') {
        return Err(InventoryError::InvalidPublisher(
            "name must not contain ':'".to_string(),
        ));
    }
    Ok(())
}

/// A stored `pubkey` is only ever read as a base64 32-byte ed25519
/// verifying key — refuse anything else so non-keys never persist.
fn validate_pubkey(pubkey: &str) -> Result<()> {
    let invalid = |why: &str| InventoryError::InvalidPublisher(format!("pubkey {why}"));
    let bytes = B64
        .decode(pubkey.trim())
        .map_err(|_| invalid("is not base64"))?;
    let bytes: [u8; 32] = bytes.try_into().map_err(|_| invalid("is not 32 bytes"))?;
    ed25519_dalek::VerifyingKey::from_bytes(&bytes)
        .map_err(|_| invalid("is not a valid ed25519 key"))?;
    Ok(())
}

/// CRUD over `publishers`. Cheap to clone (the pool is an `Arc`).
#[derive(Clone)]
pub struct PublisherStore {
    pool: SqlitePool,
}

impl PublisherStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// The publisher row for `name`, or `None` when the key was never
    /// trusted — an absent row makes any signature claiming `name`
    /// unverifiable.
    pub async fn get(&self, name: &str) -> Result<Option<Publisher>> {
        let row = sqlx::query(
            "SELECT name, pubkey, added_by, added_at
             FROM publishers WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(publisher_from_row))
    }

    /// Record (or replace) a trusted key. Re-adding under the same name
    /// overwrites the row wholesale — rotating a publisher's key is an
    /// explicit re-add, and the new key is the truth going forward.
    ///
    /// Validates before writing: `name` must satisfy
    /// [`validate_publisher_name`] and `pubkey` must decode as a real
    /// ed25519 verifying key — other writers than the CLI exist (or
    /// will), and the store is the last line of defense.
    pub async fn add(&self, publisher: &Publisher) -> Result<()> {
        validate_publisher_name(&publisher.name)?;
        validate_pubkey(&publisher.pubkey)?;
        sqlx::query(
            "INSERT INTO publishers (name, pubkey, added_by, added_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (name) DO UPDATE SET
                pubkey = excluded.pubkey,
                added_by = excluded.added_by,
                added_at = excluded.added_at",
        )
        .bind(&publisher.name)
        .bind(&publisher.pubkey)
        .bind(&publisher.added_by)
        .bind(publisher.added_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Drop `name` from the trust root — every `.sig` claiming it
    /// immediately becomes unverifiable (fail closed). Returns whether
    /// a row existed.
    pub async fn remove(&self, name: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM publishers WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Every publisher row, ordered by name for stable reporting.
    pub async fn list(&self) -> Result<Vec<Publisher>> {
        let rows = sqlx::query(
            "SELECT name, pubkey, added_by, added_at
             FROM publishers ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(publisher_from_row).collect())
    }
}

impl Inventory {
    /// The publisher trust store on this inventory's pool — the same
    /// database every other platform table lives in.
    pub fn publishers(&self) -> PublisherStore {
        PublisherStore::new(self.pool().clone())
    }
}

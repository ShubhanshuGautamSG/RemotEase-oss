use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use remotease_inventory::Inventory;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::capability::{Actor, CapabilityError};

/// SHA-256 hex of the canonical JSON serialization of `input`.
///
/// `serde_json` maps are B-tree ordered, so `to_vec` is deterministic for a
/// given `Value` — the same logical input always hashes identically. Raw
/// inputs (which may embed secret refs or credentials) are never persisted.
///
/// Capabilities submitting jobs hash their input with this same function so
/// the `jobs.input_hash` column matches the audit row's.
pub fn input_hash(input: &Value) -> String {
    let canonical = serde_json::to_vec(input).unwrap_or_default();
    let digest = Sha256::digest(&canonical);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Longest capability name stored in an audit row. Registered names are far
/// shorter; this bounds what an unknown, caller-supplied name can cost.
const MAX_AUDIT_NAME_CHARS: usize = 256;

fn bounded(name: &str) -> &str {
    match name.char_indices().nth(MAX_AUDIT_NAME_CHARS) {
        Some((end, _)) => &name[..end],
        None => name,
    }
}

fn outcome(result: &Result<Value, CapabilityError>) -> String {
    match result {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("error:{}", e.code()),
    }
}

/// Append exactly one audit row for an invoke attempt. `outcome` is a bare
/// code (`ok` / `error:<code>`) — error messages are not stored, since they
/// could echo input material.
pub(crate) async fn record(
    inventory: &Inventory,
    actor: &Actor,
    capability: &str,
    input: &Value,
    result: &Result<Value, CapabilityError>,
) -> Result<(), sqlx::Error> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    sqlx::query(
        "INSERT INTO audit (ts, actor, capability, input_hash, outcome)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(ts)
    .bind(actor.to_string())
    .bind(bounded(capability))
    .bind(input_hash(input))
    .bind(outcome(result))
    .execute(inventory.pool())
    .await?;
    Ok(())
}

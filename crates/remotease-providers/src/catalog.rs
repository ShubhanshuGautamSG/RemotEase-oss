//! The bundled curated catalog format shared by every adapter — plus the
//! staleness rule applied when `provider.plans`/`market.search` surface
//! catalog rows.
//!
//! `verified_at` is the unix-second timestamp the bundled prices were
//! last checked against the provider's published rates. It is honest:
//! set it to the date the catalog was authored or re-verified, never a
//! guess at "now". Rows whose `verified_at` is absent or older than
//! [`CATALOG_TTL_SECS`] are flagged `stale` by `provider.plans` so stale
//! pricing is never silently presented as live.

use serde::Deserialize;

use crate::{ProviderPlan, ProviderRegion};

/// Age past which a catalog row counts as stale — 30 days.
pub const CATALOG_TTL_SECS: i64 = 30 * 24 * 60 * 60;

/// The shape of `catalog/<provider>.json`: curated regions + plans plus
/// the verification stamp.
#[derive(Deserialize)]
pub struct Catalog {
    /// Unix seconds the curated prices were last verified — `None` on
    /// catalogs that predate the staleness fields (those rows flag
    /// `stale`).
    #[serde(default)]
    pub verified_at: Option<i64>,
    pub regions: Vec<ProviderRegion>,
    pub plans: Vec<ProviderPlan>,
}

/// `stale` = no verification timestamp at all, or one older than the
/// TTL. A timestamp in the future (clock skew) counts as fresh rather
/// than failing closed — the row is at worst as honest as its stamp.
pub fn is_stale(verified_at: Option<i64>, now: i64) -> bool {
    match verified_at {
        Some(ts) => now.saturating_sub(ts) > CATALOG_TTL_SECS,
        None => true,
    }
}

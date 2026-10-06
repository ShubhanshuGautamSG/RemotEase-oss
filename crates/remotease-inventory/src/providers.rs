use std::time::{SystemTime, UNIX_EPOCH};

use remotease_secrets::SecretRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::{Inventory, InventoryError, Result};

/// Where a cached `market_plans` row came from: the bundled curated catalog
/// or a live provider sync. Live rows are replaceable; curated rows are the
/// always-available baseline and are never deleted by a sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketPlanSource {
    Curated,
    Live,
}

impl MarketPlanSource {
    fn as_str(self) -> &'static str {
        match self {
            MarketPlanSource::Curated => "curated",
            MarketPlanSource::Live => "live",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "curated" => Ok(MarketPlanSource::Curated),
            "live" => Ok(MarketPlanSource::Live),
            other => Err(InventoryError::Corrupt(format!(
                "unknown market plan source: {other}"
            ))),
        }
    }
}

/// Outcome of the save-time `check_token` call on a `provider_links` row:
/// `Ok` — the provider verified the token; `Pending` — the provider was
/// unreachable so the token is stored unproven; `Rejected` — refused
/// (reserved for recheck tooling; `provider.link` never persists it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderTokenCheck {
    Ok,
    Pending,
    Rejected,
}

impl ProviderTokenCheck {
    fn as_str(self) -> &'static str {
        match self {
            ProviderTokenCheck::Ok => "ok",
            ProviderTokenCheck::Pending => "pending",
            ProviderTokenCheck::Rejected => "rejected",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "ok" => Ok(ProviderTokenCheck::Ok),
            "pending" => Ok(ProviderTokenCheck::Pending),
            "rejected" => Ok(ProviderTokenCheck::Rejected),
            other => Err(InventoryError::Corrupt(format!(
                "unknown provider token check: {other}"
            ))),
        }
    }
}

/// A `provider_links` row as `provider.list` needs it: the provider id and
/// its stored `token_check` — never the ref itself.
#[derive(Debug, Clone)]
pub struct ProviderLinkRow {
    pub provider: String,
    pub token_check: ProviderTokenCheck,
}

/// A cached plan row from `market_plans`. `plan` is the ProviderPlan JSON
/// document as stored — the inventory layer treats it opaquely.
#[derive(Debug, Clone)]
pub struct ProviderPlanRow {
    pub provider: String,
    pub plan_id: String,
    /// The `ProviderPlan` JSON document (id, specs, price, regions).
    pub plan: Value,
    pub source: MarketPlanSource,
    /// Unix seconds the row was fetched/seeded, stored as TEXT.
    pub fetched_at: String,
}

fn plan_row_from_row(row: &SqliteRow) -> Result<ProviderPlanRow> {
    let json: String = row.get("json");
    let source: String = row.get("source");
    Ok(ProviderPlanRow {
        provider: row.get("provider"),
        plan_id: row.get("plan_id"),
        plan: serde_json::from_str(&json)
            .map_err(|e| InventoryError::Corrupt(format!("bad market plan json: {e}")))?,
        source: MarketPlanSource::parse(&source)?,
        fetched_at: row.get("fetched_at"),
    })
}

/// Unix seconds, stringified — these tables store timestamps as TEXT.
fn now_text() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

impl Inventory {
    /// Link `provider` to the opaque `token:*` ref for its API token,
    /// recording the save-time `check` outcome. Re-linking replaces the
    /// ref and the check alike. Only the ref is stored — token material
    /// lives exclusively in the secrets store.
    pub async fn link_provider(
        &self,
        provider: &str,
        token_ref: &SecretRef,
        check: ProviderTokenCheck,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO provider_links (provider, token_ref, created_at, token_check) VALUES (?, ?, ?, ?)
             ON CONFLICT (provider) DO UPDATE SET
                token_ref = excluded.token_ref,
                created_at = excluded.created_at,
                token_check = excluded.token_check",
        )
        .bind(provider)
        .bind(&token_ref.0)
        .bind(now_text())
        .bind(check.as_str())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Remove a provider's link. Deleting a missing link is a no-op.
    pub async fn unlink_provider(&self, provider: &str) -> Result<()> {
        sqlx::query("DELETE FROM provider_links WHERE provider = ?")
            .bind(provider)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The opaque `token:*` ref for a linked provider, resolvable only
    /// host-side inside `provider.*` capabilities.
    pub async fn provider_link(&self, provider: &str) -> Result<Option<SecretRef>> {
        let row = sqlx::query("SELECT token_ref FROM provider_links WHERE provider = ?")
            .bind(provider)
            .fetch_optional(self.pool())
            .await?;
        Ok(row.map(|r| SecretRef(r.get("token_ref"))))
    }

    /// Provider ids of every link — refs are never listed out in bulk.
    pub async fn list_provider_links(&self) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT provider FROM provider_links ORDER BY provider")
            .fetch_all(self.pool())
            .await?;
        Ok(rows.iter().map(|r| r.get("provider")).collect())
    }

    /// Every link's provider id + `token_check`, ordered by provider —
    /// `provider.list` badges from this; the ref column is not selected.
    pub async fn list_provider_link_rows(&self) -> Result<Vec<ProviderLinkRow>> {
        let rows =
            sqlx::query("SELECT provider, token_check FROM provider_links ORDER BY provider")
                .fetch_all(self.pool())
                .await?;
        rows.iter()
            .map(|r| {
                let check: String = r.get("token_check");
                Ok(ProviderLinkRow {
                    provider: r.get("provider"),
                    token_check: ProviderTokenCheck::parse(&check)?,
                })
            })
            .collect()
    }

    /// Insert or replace the cached plan row keyed
    /// `(provider, plan_id, source)` — a live upsert can shadow a curated
    /// row for the same plan without deleting it, so the bundled fallback
    /// survives any later sync.
    pub async fn upsert_market_plan(
        &self,
        provider: &str,
        plan_id: &str,
        plan: &Value,
        source: MarketPlanSource,
    ) -> Result<()> {
        let json = serde_json::to_string(plan)?;
        sqlx::query(
            "INSERT INTO market_plans (provider, plan_id, json, source, fetched_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (provider, plan_id, source) DO UPDATE SET
                json = excluded.json,
                fetched_at = excluded.fetched_at",
        )
        .bind(provider)
        .bind(plan_id)
        .bind(json)
        .bind(source.as_str())
        .bind(now_text())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Atomically replace `provider`'s `live` rows with `plans` (one
    /// transaction): a failed write can't leave a half-published catalog,
    /// and two racing syncs can't interleave their delete/insert
    /// sequences — the last committed snapshot wins wholesale.
    pub async fn replace_live_plans(
        &self,
        provider: &str,
        plans: &[(String, Value)],
    ) -> Result<()> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("DELETE FROM market_plans WHERE provider = ? AND source = 'live'")
            .bind(provider)
            .execute(&mut *tx)
            .await?;
        for (plan_id, plan) in plans {
            let json = serde_json::to_string(plan)?;
            sqlx::query(
                "INSERT INTO market_plans (provider, plan_id, json, source, fetched_at)
                 VALUES (?, ?, ?, 'live', ?)
                 ON CONFLICT (provider, plan_id, source) DO UPDATE SET
                    json = excluded.json,
                    fetched_at = excluded.fetched_at",
            )
            .bind(provider)
            .bind(plan_id)
            .bind(json)
            .bind(now_text())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Cached plan rows, ordered `(provider, plan_id)`; `Some(provider)`
    /// restricts to one provider's rows.
    pub async fn market_plans(&self, provider: Option<&str>) -> Result<Vec<ProviderPlanRow>> {
        const COLS: &str = "provider, plan_id, json, source, fetched_at";
        let rows = match provider {
            Some(p) => {
                sqlx::query(&format!(
                    "SELECT {COLS} FROM market_plans WHERE provider = ? ORDER BY plan_id"
                ))
                .bind(p)
                .fetch_all(self.pool())
                .await?
            }
            None => {
                sqlx::query(&format!(
                    "SELECT {COLS} FROM market_plans ORDER BY provider, plan_id"
                ))
                .fetch_all(self.pool())
                .await?
            }
        };
        let parsed: Vec<ProviderPlanRow> =
            rows.iter().map(plan_row_from_row).collect::<Result<_>>()?;
        // Both a curated and a live row may exist for one (provider,
        // plan_id) — the live row is fresher and wins the merge; the
        // curated row stays on disk as the fallback it is.
        let mut deduped: Vec<ProviderPlanRow> = Vec::with_capacity(parsed.len());
        for row in parsed {
            if let Some(existing) = deduped
                .iter_mut()
                .find(|r| r.provider == row.provider && r.plan_id == row.plan_id)
            {
                if row.source == MarketPlanSource::Live {
                    *existing = row;
                }
            } else {
                deduped.push(row);
            }
        }
        Ok(deduped)
    }

    /// Delete only the `live` rows for `provider` — a sync replaces them in
    /// bulk. Curated rows are the baseline and are always kept.
    pub async fn clear_live_plans(&self, provider: &str) -> Result<()> {
        sqlx::query("DELETE FROM market_plans WHERE provider = ? AND source = 'live'")
            .bind(provider)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Delete only the `curated` rows for `provider` — reseeding after a
    /// bundled-catalog change replaces them in bulk so obsolete or stale
    /// plan JSON never survives an upgrade.
    pub async fn clear_curated_plans(&self, provider: &str) -> Result<()> {
        sqlx::query("DELETE FROM market_plans WHERE provider = ? AND source = 'curated'")
            .bind(provider)
            .execute(self.pool())
            .await?;
        Ok(())
    }
}

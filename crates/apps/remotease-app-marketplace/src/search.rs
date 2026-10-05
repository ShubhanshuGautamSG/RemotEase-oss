//! `market.search` — the cached plan catalog filtered and sorted for the
//! marketplace page.
//!
//! The cap is implemented as `provider.plans` + [`core::search_filter`]:
//! the `market_plans` table is reachable through that one primitive only,
//! so the catalog's curated-seed and live-merge rules apply identically
//! whether the caller asks here or asks `provider.plans` directly.

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core::{self, CoreError, MarketPlan};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

/// Map the shared core's errors onto this shell's error type — variants
/// line up one-to-one so the wire code matches the guest's.
fn cerr(e: CoreError) -> CapabilityError {
    match e {
        CoreError::InvalidInput(m) => CapabilityError::InvalidInput(m),
        CoreError::NotFound(m) => CapabilityError::NotFound(m),
        CoreError::Internal(m) => CapabilityError::Internal(m),
    }
}

/// The registry hop every platform access takes — same actor, same
/// audit, same flag checks as a direct caller or a plugin `cap_call`.
async fn cap(ctx: &CallCtx, name: &str, input: Value) -> Result<Value, CapabilityError> {
    ctx.registry.invoke_nested(ctx, name, input).await
}

/// `market.search{provider?, region?, min_vcpu?, min_ram_gb?,
/// min_disk_gb?, max_price_usd?} → {plans:[…]}` — the filtered catalog.
/// An unknown provider id is `not_found` (propagated from
/// `provider.plans`), never an empty list that hides a typo.
pub struct SearchCapability;

#[async_trait]
impl Capability for SearchCapability {
    fn name(&self) -> &'static str {
        "market.search"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::search();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let filter = core::search_input(&input).map_err(cerr)?;

        // Scope the catalog read to the provider filter when given —
        // `provider.plans` rejects unknown ids with NotFound.
        let req = match &filter.provider {
            Some(p) => json!({ "provider": p }),
            None => json!({}),
        };
        let out = cap(ctx, "provider.plans", req).await?;
        let rows = out["plans"]
            .as_array()
            .ok_or_else(|| internal("provider.plans reply missing plans"))?;
        let mut plans = Vec::with_capacity(rows.len());
        for row in rows {
            plans.push(MarketPlan::from_json(row).map_err(cerr)?);
        }

        let filtered = core::search_filter(plans, &filter);
        Ok(json!({
            "plans": filtered.iter().map(MarketPlan::to_json).collect::<Vec<_>>()
        }))
    }
}

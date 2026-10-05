//! The `marketplace` app's pure core: the plan-row type both shells
//! share, filter/sort for `market.search`, input validation, and the
//! capability schemas.
//!
//! Two shells share this module verbatim — the in-tree capabilities
//! (async [`remotease_registry::Capability`] impls that reroute every
//! platform touch through the registry's `provider.*`/`secrets.*`/
//! `inventory.vps.*`/`ssh.*` primitives) and the wasm32-wasip1 guest
//! (`PluginCapability` impls in `src/bin/market_plugin.rs` driving the
//! same primitives via `cap_call`). Nothing here touches the registry,
//! inventory, secrets, files, or the network, so it compiles cleanly on
//! both targets.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `market.provision` job's approval gate — the checkpoint after
/// which money moves. `ProvisionJob::destructive_steps` and the wasm
/// twin's manifest `gated_steps` both name it.
pub const CREATE_STEP: &str = "create";

/// The `market.destroy` job's approval gate — the checkpoint after
/// which the provider-side teardown happens.
pub const DESTROY_STEP: &str = "destroy";

/// Errors the pure core reports. Each shell maps the variants onto its
/// own error type (`CapabilityError`/`GuestError`) one-to-one, so the
/// wire codes are identical whichever side produced the failure.
#[derive(Debug)]
pub enum CoreError {
    InvalidInput(String),
    NotFound(String),
    Internal(String),
}

impl CoreError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidInput(msg.into())
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
}

/// `(input, output)` JSON schemas per capability — both shells declare
/// the identical wire contract by construction.
pub mod schema {
    use serde_json::{Value, json};

    pub fn search() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "region": { "type": "string" },
                    "min_vcpu": { "type": "integer", "minimum": 0 },
                    "min_ram_gb": { "type": "number", "minimum": 0 },
                    "min_disk_gb": { "type": "integer", "minimum": 0 },
                    "max_price_usd": { "type": "number", "minimum": 0 }
                },
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "plans": { "type": "array", "items": { "type": "object" } } },
                "required": ["plans"]
            }),
        )
    }

    pub fn provision() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "plan_id": { "type": "string" },
                    "region": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["provider", "plan_id", "region", "name"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        )
    }

    pub fn destroy() -> (Value, Value) {
        (
            json!({
                "type": "object",
                "description": "Permanently destroys the server at the provider — real infrastructure and billing, irreversible. Runs as an approval-gated job.",
                "properties": {
                    "provider": { "type": "string" },
                    "server_id": { "type": "string" }
                },
                "required": ["provider", "server_id"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        )
    }
}

// ── plans ───────────────────────────────────────────────────────────

/// A marketplace plan row — the `provider.plans` wire shape: the
/// `ProviderPlan` document plus the catalog fields that primitive
/// injects (`provider`, `source`, `fetched_at`, `catalog_verified_at`,
/// `stale`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketPlan {
    #[serde(default)]
    pub provider: String,
    pub id: String,
    pub name: String,
    pub vcpus: u32,
    pub ram_gb: f64,
    pub disk_gb: u32,
    pub price_monthly_usd: f64,
    /// Per-region USD list prices when the provider prices by location
    /// (Hetzner) — `market.provision` quotes the region's own price on
    /// its approval line when present.
    #[serde(default)]
    pub price_by_region: std::collections::BTreeMap<String, f64>,
    #[serde(default)]
    pub regions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<String>,
    /// Unix-second timestamp this row's pricing was last verified —
    /// the sync instant on live rows, the catalog's `verified_at` on
    /// curated ones. Absent = never verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_verified_at: Option<i64>,
    /// `true` when `catalog_verified_at` is absent or older than the
    /// catalog TTL — stale pricing is flagged, never silently live.
    #[serde(default)]
    pub stale: bool,
}

impl MarketPlan {
    /// Parse one `provider.plans` row. A malformed row is catalog
    /// corruption, not caller error — hence `Internal`.
    pub fn from_json(v: &Value) -> Result<MarketPlan, CoreError> {
        serde_json::from_value(v.clone())
            .map_err(|e| CoreError::internal(format!("bad market plan row: {e}")))
    }

    /// Back to the `provider.plans` wire shape.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}

/// The plan with `plan_id` inside a `provider.plans{…}` reply — used by
/// `market.provision` for the submit-time fail-fast and by the job for
/// the execution-time price.
pub fn find_plan(plans_reply: &Value, plan_id: &str) -> Result<MarketPlan, CoreError> {
    let plans = plans_reply["plans"]
        .as_array()
        .ok_or_else(|| CoreError::internal("provider.plans reply missing plans"))?;
    for p in plans {
        let plan = MarketPlan::from_json(p)?;
        if plan.id == plan_id {
            return Ok(plan);
        }
    }
    Err(CoreError::not_found(format!("plan {plan_id}")))
}

// ── market.search ───────────────────────────────────────────────────

/// `market.search`'s validated input — every field optional; absent
/// means unconstrained.
#[derive(Debug, Default)]
pub struct SearchFilter {
    pub provider: Option<String>,
    pub region: Option<String>,
    pub min_vcpu: Option<u32>,
    pub min_ram_gb: Option<f64>,
    pub min_disk_gb: Option<u32>,
    pub max_price_usd: Option<f64>,
}

impl SearchFilter {
    pub fn matches(&self, plan: &MarketPlan) -> bool {
        self.provider.as_deref().is_none_or(|f| f == plan.provider)
            && self
                .region
                .as_deref()
                .is_none_or(|r| plan.regions.iter().any(|pr| pr == r))
            && self.min_vcpu.is_none_or(|n| plan.vcpus >= n)
            && self.min_ram_gb.is_none_or(|n| plan.ram_gb >= n)
            && self.min_disk_gb.is_none_or(|n| plan.disk_gb >= n)
            && self
                .max_price_usd
                .is_none_or(|n| plan.price_monthly_usd <= n)
    }
}

/// `input[field]` as an optional non-negative integer.
fn opt_u32(input: &Value, field: &str) -> Result<Option<u32>, CoreError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| CoreError::invalid(format!("{field} must be a non-negative integer"))),
    }
}

/// `input[field]` as an optional non-negative number.
fn opt_f64(input: &Value, field: &str) -> Result<Option<f64>, CoreError> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v.as_f64().filter(|n| *n >= 0.0).ok_or_else(|| {
                CoreError::invalid(format!("{field} must be a non-negative number"))
            })?;
            Ok(Some(n))
        }
    }
}

pub fn search_input(input: &Value) -> Result<SearchFilter, CoreError> {
    Ok(SearchFilter {
        provider: input["provider"].as_str().map(str::to_string),
        region: input["region"].as_str().map(str::to_string),
        min_vcpu: opt_u32(input, "min_vcpu")?,
        min_ram_gb: opt_f64(input, "min_ram_gb")?,
        min_disk_gb: opt_u32(input, "min_disk_gb")?,
        max_price_usd: opt_f64(input, "max_price_usd")?,
    })
}

/// Keep the plans matching `f`, sorted price ascending, ram descending
/// on ties — the "cheapest that fits" ordering the marketplace page shows.
pub fn search_filter(mut plans: Vec<MarketPlan>, f: &SearchFilter) -> Vec<MarketPlan> {
    plans.retain(|p| f.matches(p));
    plans.sort_by(|a, b| {
        a.price_monthly_usd
            .partial_cmp(&b.price_monthly_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.ram_gb
                    .partial_cmp(&a.ram_gb)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    plans
}

// ── market.provision ────────────────────────────────────────────────

/// `market.provision`'s validated input — all four fields required:
/// the job needs to know exactly what to order before it can spend.
#[derive(Debug)]
pub struct ProvisionInput {
    pub provider: String,
    pub plan_id: String,
    pub region: String,
    pub name: String,
}

/// `input[field]` as a required non-empty string.
fn required(input: &Value, field: &str) -> Result<String, CoreError> {
    let v = input[field]
        .as_str()
        .ok_or_else(|| CoreError::invalid(format!("{field} must be a string")))?;
    if v.is_empty() {
        return Err(CoreError::invalid(format!("{field} must not be empty")));
    }
    Ok(v.to_string())
}

pub fn provision_input(input: &Value) -> Result<ProvisionInput, CoreError> {
    Ok(ProvisionInput {
        provider: required(input, "provider")?,
        plan_id: required(input, "plan_id")?,
        region: required(input, "region")?,
        name: required(input, "name")?,
    })
}

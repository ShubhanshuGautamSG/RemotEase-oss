//! `provider.*` — the provider marketplace primitives: `list` describes the
//! adapter catalog, `link` seals a provider API token under a `token:*` ref
//! after a live validation call, `plans` serves the cached plan catalog,
//! `sync` refreshes `live` plan rows from the provider API, and the
//! `create`/`status`/`wait`/`delete` lifecycle caps drive a server from
//! order to destroy — `create` and `delete` flagged destructive so they run
//! only inside approval-gated jobs.
//!
//! Provider HTTP lives only in `remotease-providers` — the adapters run
//! here, host-side, on a shared [`HttpClient`]. Token material never leaves
//! these caps: it is sealed via `secrets.put(Token, …)` and resolved with
//! `secrets.resolve` only to authenticate an adapter call. The raw token
//! feeds nothing but the registry's one-way audit input hash — exactly how
//! `vps.import` treats `root_password`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use remotease_inventory::{MarketPlanSource, ProviderTokenCheck};
use remotease_providers::{
    AdapterRegistry, CreateSpec, HttpClient, LinkedToken, ProviderAdapter, ProviderError,
    ServerStatus,
};
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use remotease_secrets::{SecretKind, SecretRef};
use serde_json::{Value, json};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn invalid(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::InvalidInput(msg.into())
}

/// `input[field]` as a required string.
fn required_str(input: &Value, field: &str) -> Result<String, CapabilityError> {
    input[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid(format!("{field} must be a string")))
}

/// Adapter failures: a rejected token is a permission problem; everything
/// else is internal detail. `ProviderError` messages are already bounded
/// and token-free, so stringifying is safe for audit-facing output.
fn provider_err(provider: &str, e: ProviderError) -> CapabilityError {
    match e {
        ProviderError::Unauthorized { message } => {
            CapabilityError::PermissionDenied(format!("{provider} rejected the token: {message}"))
        }
        other => internal(format!("{provider}: {other}")),
    }
}

fn adapter_or_not_found(
    registry: &AdapterRegistry,
    id: &str,
) -> Result<Arc<dyn ProviderAdapter>, CapabilityError> {
    registry
        .get(id)
        .ok_or_else(|| CapabilityError::NotFound(format!("provider {id}")))
}

/// `destructive` lifecycle caps (create/delete) refuse to run unless the
/// invoking job has passed a *gated* approval checkpoint — `in_job` alone
/// only proves job scope, not that a human approved the spend.
fn require_job_scope(ctx: &CallCtx, name: &str) -> Result<(), CapabilityError> {
    match &ctx.in_job {
        Some(job) if job.gate_passed() => Ok(()),
        _ => Err(CapabilityError::PermissionDenied(format!(
            "{name} runs only past an approved checkpoint of an approval-gated job — submit via market.provision or market.destroy"
        ))),
    }
}

/// `server_id` is interpolated into the provider's request path — a value
/// carrying `/`, `?`, `#`, or `%` could retarget the call or smuggle a
/// query. Provider ids are all `[A-Za-z0-9._~-]` today; anything else is
/// rejected before the adapter sees it.
fn check_server_id(id: &str) -> Result<(), CapabilityError> {
    let ok = !id.is_empty()
        && id.len() <= 256
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '~'));
    if ok {
        Ok(())
    } else {
        Err(CapabilityError::InvalidInput(
            "server_id contains characters unsafe for a provider request path".to_string(),
        ))
    }
}

/// Seed `adapter`'s bundled catalog into `market_plans` as `curated` rows —
/// and RESEED when the bundled catalog no longer matches them. A cached
/// row from an older build would otherwise serve stale prices under the
/// new catalog's `verified_at` stamp; curated rows are the bundled
/// catalog's mirror, so a changed catalog replaces them wholesale
/// (obsolete plan ids included). Live rows keyed by
/// (provider, plan_id, source) never displace the curated set, so a
/// live-first sync can't starve the bundled fallback.
async fn seed_curated(ctx: &CallCtx, adapter: &dyn ProviderAdapter) -> Result<(), CapabilityError> {
    let bundled: Vec<(String, serde_json::Value)> = adapter
        .curated_plans()
        .iter()
        .map(|plan| {
            serde_json::to_value(plan)
                .map(|doc| (plan.id.clone(), doc))
                .map_err(|e| internal(e.to_string()))
        })
        .collect::<Result<_, _>>()?;
    let existing = ctx
        .inventory
        .market_plans(Some(adapter.id()))
        .await
        .map_err(|e| internal(e.to_string()))?;
    let curated: Vec<_> = existing
        .iter()
        .filter(|r| r.source == MarketPlanSource::Curated)
        .collect();
    let in_sync = curated.len() == bundled.len()
        && curated.iter().all(|row| {
            bundled
                .iter()
                .any(|(id, doc)| *id == row.plan_id && *doc == row.plan)
        });
    if in_sync {
        return Ok(());
    }
    ctx.inventory
        .clear_curated_plans(adapter.id())
        .await
        .map_err(|e| internal(e.to_string()))?;
    for (plan_id, doc) in bundled {
        ctx.inventory
            .upsert_market_plan(adapter.id(), &plan_id, &doc, MarketPlanSource::Curated)
            .await
            .map_err(|e| internal(e.to_string()))?;
    }
    Ok(())
}

/// Resolve a linked provider's `token:*` ref to its material. Host-side
/// only — the returned [`LinkedToken`] exists solely to authenticate the
/// next adapter call.
async fn resolve_token(ctx: &CallCtx, provider: &str) -> Result<LinkedToken, CapabilityError> {
    let token_ref = ctx
        .inventory
        .provider_link(provider)
        .await
        .map_err(|e| internal(e.to_string()))?
        .ok_or_else(|| CapabilityError::NotFound(format!("provider {provider} is not linked")))?;
    let secrets = Arc::clone(&ctx.secrets);
    let material = tokio::task::spawn_blocking(move || secrets.resolve(&token_ref))
        .await
        .map_err(|e| internal(format!("secrets resolve panicked: {e}")))?
        .map_err(|e| internal(format!("could not resolve token ref: {e}")))?;
    let token = String::from_utf8(material.to_vec())
        .map_err(|_| internal("provider token is not valid utf-8"))?;
    Ok(LinkedToken::new(token))
}

/// `provider.list{}` → every adapter as `{id, name, linked, regions}`.
/// `linked` comes from `provider_links` — the token ref is never returned.
pub struct ProviderListCapability {
    adapters: Arc<AdapterRegistry>,
}

#[async_trait]
impl Capability for ProviderListCapability {
    fn name(&self) -> &'static str {
        "provider.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            output: json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "name": { "type": "string" },
                        "linked": { "type": "boolean" },
                        "token_check": { "type": "string", "enum": ["ok", "pending", "rejected"] },
                        "regions": { "type": "array" }
                    },
                    "required": ["id", "name", "linked", "regions"]
                }
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let linked: BTreeMap<String, ProviderTokenCheck> = ctx
            .inventory
            .list_provider_link_rows()
            .await
            .map_err(|e| internal(e.to_string()))?
            .into_iter()
            .map(|r| (r.provider, r.token_check))
            .collect();
        let mut out = Vec::new();
        for meta in self.adapters.list() {
            let adapter = adapter_or_not_found(&self.adapters, meta.id)?;
            let mut row = json!({
                "id": meta.id,
                "name": meta.name,
                "linked": linked.contains_key(meta.id),
                "regions": adapter.regions(),
            });
            // `token_check` only exists once linked — the Providers page
            // badges `pending`/`rejected` off it.
            if let Some(check) = linked.get(meta.id) {
                row["token_check"] = json!(check);
            }
            out.push(row);
        }
        Ok(Value::Array(out))
    }
}

/// `provider.link{provider, token}` → `{provider, linked: true, token_check}`
/// — seal the token under a `token:*` ref, prove it against the provider
/// API's read-only account endpoint (`check_token`), then record the link.
/// A rejected token (401/403) denies with `InvalidInput` and leaves
/// neither a link row nor an orphaned secret; an unreachable provider
/// saves anyway with `token_check: "pending"` — unproven, not rejected.
pub struct ProviderLinkCapability {
    adapters: Arc<AdapterRegistry>,
    http: Arc<HttpClient>,
}

#[async_trait]
impl Capability for ProviderLinkCapability {
    fn name(&self) -> &'static str {
        "provider.link"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "token": { "type": "string" }
                },
                "required": ["provider", "token"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "linked": { "type": "boolean" },
                    "token_check": { "type": "string", "enum": ["ok", "pending"] }
                },
                "required": ["provider", "linked", "token_check"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let provider = input["provider"]
            .as_str()
            .ok_or_else(|| invalid("provider must be a string"))?;
        let token = input["token"]
            .as_str()
            .ok_or_else(|| invalid("token must be a string"))?;
        let adapter = adapter_or_not_found(&self.adapters, provider)?;

        // Seal first: after this line the material lives only in the store
        // and the in-flight `LinkedToken`.
        let secrets = Arc::clone(&ctx.secrets);
        let raw = token.to_owned();
        let token_ref =
            tokio::task::spawn_blocking(move || secrets.put(SecretKind::Token, raw.as_bytes()))
                .await
                .map_err(|e| internal(format!("secrets put panicked: {e}")))?
                .map_err(|e| internal(format!("could not store token: {e}")))?;

        let token_check = match adapter
            .check_token(&self.http, &LinkedToken::new(token))
            .await
        {
            Ok(()) => ProviderTokenCheck::Ok,
            Err(ProviderError::Unauthorized { message }) => {
                // Roll back the sealed ref — a rejected link leaves
                // nothing. The provider's own error text (already
                // bounded and token-redacted) surfaces in the refusal.
                let secrets = Arc::clone(&ctx.secrets);
                let r: SecretRef = token_ref.clone();
                let _ = tokio::task::spawn_blocking(move || secrets.delete(&r)).await;
                return Err(invalid(format!("token rejected by {provider}: {message}")));
            }
            // Transport, 5xx, rate-limit: the token isn't proven bad, so
            // the link still saves — flagged pending for the UI badge.
            Err(_) => ProviderTokenCheck::Pending,
        };

        let prior_ref = ctx
            .inventory
            .provider_link(provider)
            .await
            .map_err(|e| internal(e.to_string()))?;
        ctx.inventory
            .link_provider(provider, &token_ref, token_check)
            .await
            .map_err(|e| internal(e.to_string()))?;
        // A re-link replaces the row's ref — delete the superseded secret
        // so no orphaned token material stays sealed but unreachable.
        if let Some(old) = prior_ref
            && old != token_ref
        {
            let secrets = Arc::clone(&ctx.secrets);
            if let Err(e) = tokio::task::spawn_blocking(move || secrets.delete(&old)).await {
                tracing::warn!("superseded token secret delete failed on re-link: {e}");
            }
        }
        Ok(json!({ "provider": provider, "linked": true, "token_check": token_check }))
    }
}

/// `provider.plans{provider?}` → `{plans: […]}` — the cached catalog:
/// curated rows seeded on first read plus any `live` rows a sync merged in.
/// Never a live call; `provider.sync` owns the network.
pub struct ProviderPlansCapability {
    adapters: Arc<AdapterRegistry>,
}

#[async_trait]
impl Capability for ProviderPlansCapability {
    fn name(&self) -> &'static str {
        "provider.plans"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" }
                },
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "plans": { "type": "array", "items": { "type": "object" } }
                },
                "required": ["plans"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let filter = input.get("provider").and_then(Value::as_str);
        let targets: Vec<Arc<dyn ProviderAdapter>> = match filter {
            Some(p) => vec![adapter_or_not_found(&self.adapters, p)?],
            None => self
                .adapters
                .list()
                .iter()
                .map(|m| adapter_or_not_found(&self.adapters, m.id))
                .collect::<Result<_, _>>()?,
        };
        for adapter in &targets {
            seed_curated(ctx, adapter.as_ref()).await?;
        }
        let rows = ctx
            .inventory
            .market_plans(filter)
            .await
            .map_err(|e| internal(e.to_string()))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let plans: Vec<Value> = rows
            .iter()
            .map(|row| {
                // Staleness is honest per source: a live row was verified
                // at its sync instant (`fetched_at`); a curated row only
                // at the adapter catalog's `verified_at` stamp — and a
                // row with neither reports `stale`, never silently fresh.
                let verified_at = match row.source {
                    MarketPlanSource::Live => row.fetched_at.parse::<i64>().ok(),
                    MarketPlanSource::Curated => self
                        .adapters
                        .get(&row.provider)
                        .and_then(|a| a.catalog_verified_at()),
                };
                let mut plan = row.plan.clone();
                if let Some(obj) = plan.as_object_mut() {
                    obj.insert("provider".to_string(), json!(row.provider));
                    obj.insert("source".to_string(), json!(row.source));
                    obj.insert("fetched_at".to_string(), json!(row.fetched_at));
                    if let Some(ts) = verified_at {
                        obj.insert("catalog_verified_at".to_string(), json!(ts));
                    }
                    obj.insert(
                        "stale".to_string(),
                        json!(remotease_providers::catalog::is_stale(verified_at, now)),
                    );
                }
                plan
            })
            .collect();
        Ok(json!({ "plans": plans }))
    }
}

/// `provider.sync{provider?}` → `{synced, errors}` — for each *linked*
/// provider, `fetch_plans` replaces that provider's `live` rows wholesale
/// (`clear_live_plans` then upsert). Unlinked providers skip silently; one
/// provider's failure lands in `errors` without stopping the rest, and
/// curated rows are never deleted.
pub struct ProviderSyncCapability {
    adapters: Arc<AdapterRegistry>,
    http: Arc<HttpClient>,
}

#[async_trait]
impl Capability for ProviderSyncCapability {
    fn name(&self) -> &'static str {
        "provider.sync"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" }
                },
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "synced": { "type": "array", "items": { "type": "string" } },
                    "errors": { "type": "array", "items": { "type": "object" } }
                },
                "required": ["synced", "errors"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let filter = input.get("provider").and_then(Value::as_str);
        if let Some(p) = filter {
            adapter_or_not_found(&self.adapters, p)?;
        }
        let linked = ctx
            .inventory
            .list_provider_links()
            .await
            .map_err(|e| internal(e.to_string()))?;

        let mut synced = Vec::new();
        let mut errors = Vec::new();
        for provider in linked.into_iter().filter(|p| filter.is_none_or(|f| f == p)) {
            let Some(adapter) = self.adapters.get(&provider) else {
                errors.push(json!({
                    "provider": provider,
                    "error": "linked provider has no adapter",
                }));
                continue;
            };
            // Guarantee the curated baseline exists before merging live
            // rows over it.
            seed_curated(ctx, adapter.as_ref()).await?;
            let token = match resolve_token(ctx, &provider).await {
                Ok(t) => t,
                Err(e) => {
                    errors.push(json!({ "provider": provider, "error": e.to_string() }));
                    continue;
                }
            };
            match adapter.fetch_plans(&self.http, &token).await {
                Ok(plans) => {
                    // One transaction replaces the live set — concurrent
                    // syncs can't interleave clear+upsert sequences, and a
                    // mid-write failure can't leave a half-published
                    // catalog (last complete snapshot wins).
                    let docs = plans
                        .iter()
                        .map(|p| {
                            serde_json::to_value(p)
                                .map(|d| (p.id.clone(), d))
                                .map_err(|e| internal(e.to_string()))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    ctx.inventory
                        .replace_live_plans(&provider, &docs)
                        .await
                        .map_err(|e| internal(e.to_string()))?;
                    synced.push(json!(provider));
                }
                Err(e) => errors.push(json!({
                    "provider": provider,
                    "error": e.to_string(),
                })),
            }
        }
        Ok(json!({ "synced": synced, "errors": errors }))
    }
}

/// `provider.create{provider, plan_id, region, name, ssh_pubkey}` →
/// `{server_id, ip?}` — orders a server through the linked provider's
/// adapter. Destructive: this spends real money, so the flag restricts it
/// to approval-gated jobs. Requires a linked provider (`NotFound` when
/// unlinked); the token is resolved host-side for the adapter call only.
pub struct ProviderCreateCapability {
    adapters: Arc<AdapterRegistry>,
    http: Arc<HttpClient>,
}

#[async_trait]
impl Capability for ProviderCreateCapability {
    fn name(&self) -> &'static str {
        "provider.create"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "plan_id": { "type": "string" },
                    "region": { "type": "string" },
                    "name": { "type": "string" },
                    "ssh_pubkey": { "type": "string" }
                },
                "required": ["provider", "plan_id", "region", "name", "ssh_pubkey"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "server_id": { "type": "string" },
                    "ip": { "type": "string" }
                },
                "required": ["server_id"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: true,
            ..Default::default()
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        require_job_scope(ctx, "provider.create")?;
        let provider = input["provider"]
            .as_str()
            .ok_or_else(|| invalid("provider must be a string"))?;
        let adapter = adapter_or_not_found(&self.adapters, provider)?;
        let token = resolve_token(ctx, provider).await?;
        let spec = CreateSpec {
            plan_id: required_str(&input, "plan_id")?,
            region: required_str(&input, "region")?,
            name: required_str(&input, "name")?,
            ssh_pubkey: required_str(&input, "ssh_pubkey")?,
        };
        let created = adapter
            .create(&self.http, &token, &spec)
            .await
            .map_err(|e| provider_err(provider, e))?;
        let mut out = json!({ "server_id": created.server_id });
        if let Some(ip) = created.ip {
            out["ip"] = json!(ip);
        }
        Ok(out)
    }
}

/// `provider.status{provider, server_id}` → `{status, ip?}` — one read of
/// the server's provisioning state: `pending`, `active` (with `ip`), or
/// `failed` (with the provider's token-free message as `error`).
pub struct ProviderStatusCapability {
    adapters: Arc<AdapterRegistry>,
    http: Arc<HttpClient>,
}

fn status_json(status: ServerStatus) -> Value {
    match status {
        ServerStatus::Pending => json!({ "status": "pending" }),
        ServerStatus::Active { ip } => json!({ "status": "active", "ip": ip }),
        ServerStatus::Failed(msg) => json!({ "status": "failed", "error": msg }),
    }
}

#[async_trait]
impl Capability for ProviderStatusCapability {
    fn name(&self) -> &'static str {
        "provider.status"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server_id": { "type": "string" }
                },
                "required": ["provider", "server_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "status": { "type": "string", "enum": ["pending", "active", "failed"] },
                    "ip": { "type": "string" },
                    "error": { "type": "string" }
                },
                "required": ["status"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let provider = input["provider"]
            .as_str()
            .ok_or_else(|| invalid("provider must be a string"))?;
        let adapter = adapter_or_not_found(&self.adapters, provider)?;
        let token = resolve_token(ctx, provider).await?;
        let server_id = required_str(&input, "server_id")?;
        check_server_id(&server_id)?;
        let status = adapter
            .status(&self.http, &token, &server_id)
            .await
            .map_err(|e| provider_err(provider, e))?;
        Ok(status_json(status))
    }
}

/// `provider.preflight{provider}` → `{ok, items:[{label, ok, detail}]}` —
/// a read-only "is my setup ready?" report from the linked provider. It
/// never creates or changes anything, so it is safe to run any time (the UI
/// runs it as soon as an account is connected).
pub struct ProviderPreflightCapability {
    adapters: Arc<AdapterRegistry>,
    http: Arc<HttpClient>,
}

#[async_trait]
impl Capability for ProviderPreflightCapability {
    fn name(&self) -> &'static str {
        "provider.preflight"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "provider": { "type": "string" } },
                "required": ["provider"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "ok": { "type": "boolean" },
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string" },
                                "ok": { "type": "boolean" },
                                "detail": { "type": "string" }
                            },
                            "required": ["label", "ok", "detail"]
                        }
                    }
                },
                "required": ["ok", "items"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let provider = input["provider"]
            .as_str()
            .ok_or_else(|| invalid("provider must be a string"))?;
        let adapter = adapter_or_not_found(&self.adapters, provider)?;
        let token = resolve_token(ctx, provider).await?;
        let items = adapter
            .preflight(&self.http, &token)
            .await
            .map_err(|e| provider_err(provider, e))?;
        Ok(json!({ "ok": items.iter().all(|i| i.ok), "items": items }))
    }
}

/// `provider.wait{provider, server_id, timeout_secs?}` → `{ip, status}` —
/// host-side poll of `status` every [`POLL_INTERVAL`] until `active`,
/// `failed`, or `timeout_secs` (default 300, schema-capped at 600) elapse.
/// This is the primitive a provision job parks on; the job runner refreshes
/// the invoke deadline after host calls, so parking here is safe.
pub struct ProviderWaitCapability {
    adapters: Arc<AdapterRegistry>,
    http: Arc<HttpClient>,
}

const POLL_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 300;

#[async_trait]
impl Capability for ProviderWaitCapability {
    fn name(&self) -> &'static str {
        "provider.wait"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server_id": { "type": "string" },
                    "timeout_secs": { "type": "integer", "minimum": 0, "maximum": 600 }
                },
                "required": ["provider", "server_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "ip": { "type": "string" },
                    "status": { "type": "string" }
                },
                "required": ["ip", "status"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            long_running: true,
            ..Default::default()
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let provider = input["provider"]
            .as_str()
            .ok_or_else(|| invalid("provider must be a string"))?;
        let adapter = adapter_or_not_found(&self.adapters, provider)?;
        let token = resolve_token(ctx, provider).await?;
        let server_id = required_str(&input, "server_id")?;
        check_server_id(&server_id)?;
        let timeout_secs = input
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        // Transient transport blips must not kill a wait that can run
        // minutes — fail only after MAX_TRANSIENT_ERRORS in a row.
        let mut consecutive_errors = 0u32;
        loop {
            match adapter.status(&self.http, &token, &server_id).await {
                Ok(ServerStatus::Active { ip }) => {
                    return Ok(json!({ "ip": ip, "status": "active" }));
                }
                // Pending is the only non-terminal status — it is also the
                // last observed status when the deadline runs out below.
                Ok(ServerStatus::Pending) => {
                    consecutive_errors = 0;
                }
                Ok(ServerStatus::Failed(msg)) => {
                    return Err(internal(format!(
                        "{provider}: server {server_id} failed: {msg}"
                    )));
                }
                Err(e) => {
                    consecutive_errors += 1;
                    if consecutive_errors >= MAX_TRANSIENT_ERRORS {
                        return Err(provider_err(provider, e));
                    }
                }
            }
            // The deadline is checked before another status call is
            // accepted, and the sleep never overshoots it —
            // `timeout_secs` is a real bound, not a suggestion.
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(internal(format!(
                    "{provider}: server {server_id} still pending after {timeout_secs}s"
                )));
            }
            tokio::time::sleep(POLL_INTERVAL.min(remaining)).await;
        }
    }
}

/// Consecutive `provider.status` failures `provider.wait` tolerates
/// before surfacing the error — a paid server keeps running while the
/// job fails, so one blip must not abort the wait.
const MAX_TRANSIENT_ERRORS: u32 = 3;

/// `provider.delete{provider, server_id}` → `{deleted: true}` — destroys the
/// server at the provider for real: the instance, its disk, and its billing
/// are gone. Destructive, so it runs only inside approval-gated jobs. The
/// only refusal is an unlinked provider — inventory rows are informational
/// and never block a destroy the caller explicitly asked for.
pub struct ProviderDeleteCapability {
    adapters: Arc<AdapterRegistry>,
    http: Arc<HttpClient>,
}

#[async_trait]
impl Capability for ProviderDeleteCapability {
    fn name(&self) -> &'static str {
        "provider.delete"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "description": "Permanently destroys the server at the provider — real infrastructure and billing, irreversible. Runs inside approval-gated jobs.",
                "properties": {
                    "provider": { "type": "string" },
                    "server_id": { "type": "string" }
                },
                "required": ["provider", "server_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "deleted": { "type": "boolean" }
                },
                "required": ["deleted"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: true,
            ..Default::default()
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        require_job_scope(ctx, "provider.delete")?;
        let provider = input["provider"]
            .as_str()
            .ok_or_else(|| invalid("provider must be a string"))?;
        let adapter = adapter_or_not_found(&self.adapters, provider)?;
        let token = resolve_token(ctx, provider).await?;
        let server_id = required_str(&input, "server_id")?;
        check_server_id(&server_id)?;
        adapter
            .delete(&self.http, &token, &server_id)
            .await
            .map_err(|e| provider_err(provider, e))?;
        Ok(json!({ "deleted": true }))
    }
}

/// `provider.unlink{provider}` → `{provider, linked: false}` — revoke a
/// link: the `provider_links` row goes and the sealed `token:*` secret is
/// deleted with it, so nothing orphan-able is left behind.
pub struct ProviderUnlinkCapability {
    adapters: Arc<AdapterRegistry>,
}

#[async_trait]
impl Capability for ProviderUnlinkCapability {
    fn name(&self) -> &'static str {
        "provider.unlink"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" }
                },
                "required": ["provider"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "linked": { "type": "boolean" }
                },
                "required": ["provider", "linked"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let provider = input["provider"]
            .as_str()
            .ok_or_else(|| invalid("provider must be a string"))?;
        adapter_or_not_found(&self.adapters, provider)?;
        let token_ref = ctx
            .inventory
            .provider_link(provider)
            .await
            .map_err(|e| internal(e.to_string()))?
            .ok_or_else(|| {
                CapabilityError::NotFound(format!("provider {provider} is not linked"))
            })?;
        ctx.inventory
            .unlink_provider(provider)
            .await
            .map_err(|e| internal(e.to_string()))?;
        // Delete the sealed secret — the ref is unusable once unlinked.
        let secrets = Arc::clone(&ctx.secrets);
        if let Err(e) = tokio::task::spawn_blocking(move || secrets.delete(&token_ref)).await {
            tracing::warn!("token secret delete failed on unlink: {e}");
        }
        Ok(json!({ "provider": provider, "linked": false }))
    }
}

/// The `provider.*` caps over `registry` — tests inject `MockAdapter`s via
/// `AdapterRegistry::with_adapters`; `lib.rs` wires `AdapterRegistry::new()`.
/// Every cap that reaches a provider API shares one `HttpClient` (15s
/// timeout, no cross-host redirects).
pub fn provider_capabilities(registry: Arc<AdapterRegistry>) -> Vec<Arc<dyn Capability>> {
    provider_capabilities_with_http(registry, Arc::new(HttpClient::new()))
}

/// Same caps over a caller-supplied `HttpClient` — tests point it at a
/// local stub (`HttpClient::with_base_url`) to drive a real adapter
/// end to end through the registry.
pub fn provider_capabilities_with_http(
    registry: Arc<AdapterRegistry>,
    http: Arc<HttpClient>,
) -> Vec<Arc<dyn Capability>> {
    vec![
        Arc::new(ProviderListCapability {
            adapters: registry.clone(),
        }),
        Arc::new(ProviderLinkCapability {
            adapters: registry.clone(),
            http: http.clone(),
        }),
        Arc::new(ProviderUnlinkCapability {
            adapters: registry.clone(),
        }),
        Arc::new(ProviderPlansCapability {
            adapters: registry.clone(),
        }),
        Arc::new(ProviderSyncCapability {
            adapters: registry.clone(),
            http: http.clone(),
        }),
        Arc::new(ProviderCreateCapability {
            adapters: registry.clone(),
            http: http.clone(),
        }),
        Arc::new(ProviderStatusCapability {
            adapters: registry.clone(),
            http: http.clone(),
        }),
        Arc::new(ProviderPreflightCapability {
            adapters: registry.clone(),
            http: http.clone(),
        }),
        Arc::new(ProviderWaitCapability {
            adapters: registry.clone(),
            http: http.clone(),
        }),
        Arc::new(ProviderDeleteCapability {
            adapters: registry,
            http,
        }),
    ]
}

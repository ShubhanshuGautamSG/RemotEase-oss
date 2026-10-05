# Remotease M3 — Provider Marketplace Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A `marketplace` app that searches VPS providers (price/spec/region filters), links the user's own provider API token, and provisions a box end-to-end as a durable approval-gated job — the "find cheapest 4GB in Frankfurt → buy → import → ready" golden path. Exercises the M2 plugin spine: the app ships native in-tree **and** as a wasm guest twin, like `vps`.

**Architecture:** Two layers, matching the established pattern.

- `remotease-providers` (new native crate): the adapter catalog — `ProviderAdapter` trait + DigitalOcean/Hetzner/Vultr impls + a bundled **curated plan catalog** (JSON snapshot: plan id, vcpus, ram, disk, regions, monthly USD). Provider HTTP lives ONLY here: guests have no network and never get one — a plugin reaches provider APIs exclusively through `provider.*` capabilities, which resolve `token:*` secrets host-side.
- New platform caps in `remotease-platform-caps`: `provider.list`, `provider.link`, `provider.plans`, `provider.sync`, `provider.create`, `provider.status`, `provider.wait`, `provider.delete`.
- `remotease-app-marketplace` (in-tree app, same native+wasm-twin shape as `remotease-app-vps`): shared `core` (pure filter/sort + input parsing), native caps `market.search` + `market.provision`, and `src/bin/market_plugin.rs` guest twin. `REMOTEASE_MARKET_AS_PLUGIN=1` swaps native registration for the wasm plugin — same pattern as `REMOTEASE_VPS_AS_PLUGIN`.
- Inventory gains two tables: `provider_links` (provider → token_ref) and `market_plans` (cached plan rows, source = curated|live).

**Provision flow** (works identically native/wasm — the guest just `cap_call`s): checkpoint `create` (approval gate shows provider/plan/price) → `secrets.new_key` → `provider.create` (adapter uploads pubkey, creates server) → `provider.wait` (host-side poll until IP+active; parks the invoke — fine since M2 refreshed the epoch deadline after host calls) → `inventory.vps.add` with `key_ref` (no password path at all — key-only from birth) → best-effort `ssh.probe` → output the row. `vps.harden` can then be chained by caller.

**Data freshness** (spec §13 open question — decided): curated JSON catalog bundled in `remotease-providers` is the always-available baseline; `provider.sync` merges live API results over it into `market_plans` when a token is linked. Works offline; live prices when linked.

**Tech Stack:** existing workspace + reqwest (already a dep), tokio, serde_json, sqlx. UI: Marketplace React page.

**Spec:** `docs/superpowers/specs/2026-10-01-remotease-design.md` (§12 milestone M3)

## Global Constraints

- Localhost-only API + bearer token; **no secret material in logs/audit/API** — provider tokens enter via `provider.link` → `secrets.put` (`token:*` ref) and are resolved only inside `provider.*` caps, host-side, never returned or logged. Audit rows store input hashes only (a link call must NOT hash the raw token — hash the redacted input, exactly like `vps.import` treats `root_password`).
- `Actor::{Human,Agent}` only; plugin caps carry the caller's actor.
- `provider.create`/`provider.delete` spend/destroy real infrastructure: `flags.destructive = true`; `market.provision` submits a durable job with `create` in `gated_steps` — approval shows provider, plan, region, price.
- No new ambient authority for plugins: the marketplace guest twin's `required_caps` is exactly the cap names it calls.
- Live HTTP calls: per-request timeout (15s), HTTPS only, no redirects followed to different hosts; errors map to `CapabilityError::Internal` with status code but never response bodies that might contain tokens.
- `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` stay green after every task.
- Never create/modify `.github/workflows/` — CI lives at `docs/ci.yml`.

## Review Focus

- **Token leakage**: adapter HTTP errors, audit input hashing of `provider.link`, `provider.create` payloads (pubkey ok, token never in any log/audit/reply).
- **Money gate**: `market.provision` MUST be approval-gated before `provider.create` executes; `provider.delete` flagged destructive.
- **Curated-vs-live merge**: `market_plans` keyed `(provider, plan_id)`; live sync overwrites same-key curated rows but a failed/absent token never wipes curated data.
- **wasm parity**: `market_plugin` guest runs search/provision entirely via `cap_call`; `provider.wait` parks without fuel burn (M2 epoch refresh).
- **Fixture honesty**: adapter tests run recorded JSON fixtures, never live APIs; mock adapter exercises the whole provision job.

---

### Task 1: `remotease-providers` crate — adapter trait + types + http

**Files:**
- Create: `crates/remotease-providers/Cargo.toml`, `src/lib.rs`, `src/types.rs`, `src/http.rs`, `src/registry.rs`
- Modify: workspace `Cargo.toml` members
- Test: `crates/remotease-providers/tests/registry.rs`

**Interfaces:**
- Produces:
  - `pub struct ProviderPlan { pub id: String, pub name: String, pub vcpus: u32, pub ram_gb: f32, pub disk_gb: u32, pub price_monthly_usd: f64, pub regions: Vec<String> }`
  - `pub struct ProviderRegion { pub id: String, pub name: String }` (embedded in plan.regions as ids)
  - `pub struct CreateSpec { pub plan_id: String, pub region: String, pub name: String, pub ssh_pubkey: String }`
  - `pub struct CreatedServer { pub server_id: String, pub ip: Option<String> }`
  - `pub enum ServerStatus { Pending, Active { ip: String }, Failed(String) }`
  - `pub struct LinkedToken(pub secrecy::SecretString)` — resolved material passed to adapters; `Debug` never prints it.
  - `#[async_trait] pub trait ProviderAdapter: Send + Sync` — `fn id(&self) -> &'static str; fn name(&self) -> &'static str; fn curated_plans(&self) -> Vec<ProviderPlan>; fn regions(&self) -> Vec<ProviderRegion>;` + async `validate_token(&self, http: &HttpClient, token: &LinkedToken)`, `fetch_plans`, `create`, `status`, `delete`.
  - `pub struct HttpClient(reqwest::Client)` — 15s timeout, `user-agent: remotease/<ver>`, no secrets in any log.
  - `pub struct AdapterRegistry` — `pub fn new()` (all three adapters), `pub fn get(&self, id) -> Option<Arc<dyn ProviderAdapter>>`, `pub fn list(&self) -> Vec<AdapterMeta>`, and `#[cfg(test)] pub fn with_adapters(Vec<Arc<dyn ProviderAdapter>>)` + a `pub mod mock` (test-visible) `MockAdapter` scripted with queued responses for cap/job tests.
  - `pub enum ProviderError { Unauthorized, NotFound, RateLimited, Api{status,u16 → safe msg}, Transport(String) }` — `Display` never includes response bodies beyond a bounded, token-free message.

- [ ] **Step 1: Write the failing test** — trait object safety (`AdapterRegistry::new().get("digitalocean")` returns Some after T3; for now assert `list()` non-empty once a stub adapter exists), `ProviderError::Display` has no token material, `MockAdapter` queueing works.
- [ ] **Step 2:** run → fail (crate missing).
- [ ] **Step 3:** implement crate skeleton + a `stub` internal adapter for tests.
- [ ] **Step 4–5:** run → pass; commit `feat(providers): adapter trait + http + registry`.

### Task 2: inventory — `provider_links` + `market_plans`

**Files:**
- Create: `crates/remotease-inventory/migrations/0003_marketplace.sql`
- Modify: `crates/remotease-inventory/src/lib.rs`, new `src/providers.rs`
- Test: `crates/remotease-inventory/tests/providers.rs`

**Interfaces:**
- `provider_links(provider TEXT PK, token_ref TEXT NOT NULL, created_at TEXT)` — `Inventory::link_provider(provider, &SecretRef)`, `unlink_provider(provider)`, `provider_link(provider) -> Option<SecretRef>`, `list_provider_links() -> Vec<String>` (provider ids only — never refs out to JSON).
- `market_plans(provider TEXT, plan_id TEXT, json TEXT, source TEXT CHECK(source IN('curated','live')), fetched_at TEXT, PK(provider,plan_id))` — `upsert_market_plan`, `market_plans(provider: Option<&str>) -> Vec<ProviderPlanRow>`, `clear_live_plans(provider)` (sync replaces live rows, keeps curated).
- `ProviderPlanRow { provider, plan_id, plan: Value (the ProviderPlan JSON), source, fetched_at }`.

- [ ] **Step 1:** failing tests — link/unlink/list round-trip (refs opaque), upsert+query, `clear_live_plans` keeps curated.
- [ ] **Step 2–5:** fail → migration + methods → pass → commit `feat(inventory): provider links + plan cache tables`.

### Task 3: DigitalOcean adapter

**Files:**
- Create: `crates/remotease-providers/src/digitalocean.rs`, `crates/remotease-providers/catalog/digitalocean.json`, `tests/fixtures/do_sizes.json`, `do_droplet.json`
- Modify: `crates/remotease-providers/src/registry.rs` (register), `lib.rs`
- Test: `crates/remotease-providers/tests/digitalocean.rs`

**Interfaces:** `DigitalOceanAdapter` impls `ProviderAdapter` against `https://api.digitalocean.com/v2` — `validate_token` GET `/account`; `fetch_plans` GET `/sizes?per_page=200` (maps to `ProviderPlan`, filters `available: true`, merges `/regions` for region ids); `create` POST `/droplets` `{name, region, size, image:"ubuntu-24-04-x64", ssh_keys:[id]}` after `ensure_ssh_key` (GET `/account/keys` match by public_key, else POST to upload); `status` GET `/droplets/{id}` → Active when `status=="active"` + public IPv4; `delete` DELETE `/droplets/{id}` (204 ok, 404→NotFound).
- Curated catalog JSON: ~15 real DO plans (s-1vcpu-1gb … s-8vcpu-32gb + premium variants) with 2026 list prices — sourced from public pricing, marked `curated`.

- [ ] **Step 1:** failing tests — fixture-driven: parse `do_sizes.json` → expected plans; `create` request shape serialized correctly; 401→Unauthorized. (Adapter fns take a base-URL-overridable `HttpClient` so tests hit a `httpmock`/`wiremock`-free local stub or pure response-parse fns — prefer splitting `parse_*` pure fns from the async calls.)
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(providers): digitalocean adapter`.

### Task 4: Hetzner adapter

**Files:**
- Create: `crates/remotease-providers/src/hetzner.rs`, `catalog/hetzner.json`, `tests/fixtures/hz_server_types.json`, `hz_pricing.json`
- Test: `crates/remotease-providers/tests/hetzner.rs`

**Interfaces:** `https://api.hetzner.cloud/v1` — `validate_token` GET `/servers?per_page=1`; `fetch_plans` GET `/server_types` merged with `/pricing` (`server_type.name → price monthly`); `create` POST `/servers` `{name, server_type, location, image:"ubuntu-24.04", ssh_keys:[name-or-id]}` after `ensure_ssh_key` (`/ssh_keys`); `status` GET `/servers/{id}` → Active when `status=="running"` + public_net ipv4; `delete` DELETE `/servers/{id}`.
- Curated: ~15 Hetzner plans (cx22…cax41/ccx) with list prices.

- [ ] Same TDD shape as Task 3 — fixtures, pure parse fns, error mapping. Commit `feat(providers): hetzner adapter`.

### Task 5: Vultr adapter

**Files:**
- Create: `crates/remotease-providers/src/vultr.rs`, `catalog/vultr.json`, `tests/fixtures/vultr_plans.json`
- Test: `crates/remotease-providers/tests/vultr.rs`

**Interfaces:** `https://api.vultr.com/v2` — `validate_token` GET `/account`; `fetch_plans` GET `/plans`; `create` POST `/instances` `{region, plan, label, os_id: <ubuntu 24.04 id from /os>, sshkey_id:[id]}` after `ensure_ssh_key` (`/ssh-keys`); `status` GET `/instances/{id}` → Active when `status=="active"` + `main_ip`; `delete` DELETE `/instances/{id}`.
- Curated: ~15 Vultr plans (vc2/vhf/vhp tiers).

- [ ] Same TDD shape. Commit `feat(providers): vultr adapter`.

### Task 6: platform caps — `provider.list/link/plans/sync`

**Files:**
- Modify: `crates/remotease-platform-caps/Cargo.toml` (`remotease-providers` dep), `src/lib.rs` (`capabilities_with_home` + registration), `src/inventory.rs` (shared row helpers if needed)
- Create: `crates/remotease-platform-caps/src/providers.rs`
- Test: `crates/remotease-platform-caps/tests/providers.rs` (uses `MockAdapter` via an injectable registry — plumb `Arc<AdapterRegistry>` through `capabilities_with_home`-style constructors: `provider_capabilities(registry: Arc<AdapterRegistry>)`; `lib.rs` default = `AdapterRegistry::new()`)

**Interfaces:**
- `provider.list{} → [{id, name, linked, regions}]` — linked from `provider_links`.
- `provider.link{provider, token} → {provider, linked: true}` — `secrets.put(Token, token)` → `adapter.validate_token` (live call) → `provider_links` upsert. Invalid token → `PermissionDenied` + no row. The raw token only feeds the one-way audit input hash (same as `vps.import`'s `root_password`) — never logged, returned, or written to a table.
- `provider.plans{provider?} → {plans:[…]}` — reads `market_plans` cache; curated rows already seeded; never a live call (sync does that).
- `provider.sync{provider?} → {synced:[provider], errors:[…]}` — for each linked provider: `fetch_plans` → `clear_live_plans` + upsert as `live`; unlinked providers skip silently. On adapter error for one provider: record in `errors`, continue others. Never deletes curated rows.

- [ ] **Step 1:** failing tests with MockAdapter — link stores ref + validates (bad token rejected, no row); plans returns curated when unsynced; sync merges live over curated and survives adapter errors.
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(caps): provider list/link/plans/sync`.

### Task 7: platform caps — `provider.create/status/wait/delete`

**Files:**
- Modify: `crates/remotease-platform-caps/src/providers.rs`, `lib.rs`
- Test: `crates/remotease-platform-caps/tests/providers.rs` (extend)

**Interfaces:**
- `provider.create{provider, plan_id, region, name, ssh_pubkey} → {server_id, ip?}` — requires linked provider (`NotFound` otherwise); `flags.destructive=true`.
- `provider.status{provider, server_id} → {status: pending|active|failed, ip?}`.
- `provider.wait{provider, server_id, timeout_secs?} → {ip, status}` — host-side poll `status` every 5s up to `timeout_secs` (default 300, cap 600); returns on Active; Failed/timeout → `Internal` error naming last status. This is the primitive the provision job parks on.
- `provider.delete{provider, server_id} → {deleted: true}` — `flags.destructive=true`; refuses when an inventory `vps` row exists with matching `provider`+ip? — no: refuse only when the provider isn't linked; note in schema description that this is a real destroy call.
- All four resolve the link's `token:*` ref via `ctx.secrets.resolve` host-side; the token never crosses a boundary.

- [ ] **Step 1:** failing tests — MockAdapter-driven create→wait→status→delete; unlinked provider → NotFound; wait timeout path; destructive flags asserted on the registered meta.
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(caps): provider create/status/wait/delete`.

### Task 8: `remotease-app-marketplace` — core + native caps

**Files:**
- Create: `crates/apps/remotease-app-marketplace/Cargo.toml`, `src/lib.rs`, `src/core.rs`, `src/search.rs`, `src/provision.rs`
- Modify: workspace `Cargo.toml`, `crates/remotease-core/Cargo.toml` + `main.rs` (register; `REMOTEASE_MARKET_AS_PLUGIN` swap point)
- Test: `crates/apps/remotease-app-marketplace/tests/market.rs`

**Interfaces:**
- `core` (pure, no IO — shared by native + wasm): `search_filter(plans: Vec<MarketPlan>, f: &SearchFilter) -> Vec<MarketPlan>` (provider/region/min_vcpu/min_ram_gb/min_disk_gb/max_price_usd, sort price asc then ram desc), `provision_input(&Value) -> Result<ProvisionInput, CoreError>`, `SearchFilter`/`ProvisionInput` types.
- `market.search{provider?, region?, min_vcpu?, min_ram_gb?, min_disk_gb?, max_price_usd?} → {plans:[…]}` — implemented as `provider.plans` + `core::search_filter`, so the plans table stays reachable through one primitive only.
- `market.provision{provider, plan_id, region, name} → {job_id}` — durable job via `ctx.jobs.submit`, `requires_approval: true`, `gated_steps: ["create"]` (the manifest decl for the wasm twin declares the same). Job body (`ProvisionJob::run`): `job.checkpoint("create")` → `secrets.new_key` → `provider.create` → `provider.wait` → `inventory.vps.add{name, provider, ip, ssh_port:22, ssh_user:"root", key_ref}` → best-effort `ssh.probe` → `set_status` → output `{vps, ip, monthly_usd}`; any failure after create logs provider server_id for manual cleanup (never auto-delete — lockout-rule spirit; deletion is user-initiated via `provider.delete`).

- [ ] **Step 1:** failing tests — `search_filter` unit cases; `market.search` through a stubbed `provider.plans`; `provision` job with MockAdapter (caps registered against it) → row created, `key_ref` set, `provider.create` called once after approval, no approve → park at AwaitingApproval.
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(app): marketplace search + provision`.

### Task 9: `market_plugin` wasm guest twin

**Files:**
- Create: `crates/apps/remotease-app-marketplace/src/bin/market_plugin.rs`
- Modify: `crates/apps/remotease-app-marketplace/Cargo.toml`, `crates/remotease-core/src/main.rs` (`REMOTEASE_MARKET_AS_PLUGIN` env swap)
- Test: `crates/apps/remotease-app-marketplace/tests/wasm_market.rs`

**Interfaces:** mirror `vps_plugin.rs`: `PluginCapability` impls for `market.search`/`market.provision` built from `core` + `cap_call`; manifest `required_caps` = `["provider.list","provider.link","provider.plans","provider.sync","provider.create","provider.status","provider.wait","provider.delete","secrets.new_key","inventory.vps.add","inventory.vps.set_status","ssh.probe"]` — exactly what it calls, no more. `market.provision`'s decl declares `gated_steps: ["create"]`; `run_job` does the identical orchestration via `ctx.cap_call` + `ctx.job_checkpoint`.

- [ ] **Step 1:** failing test — build for `wasm32-wasip1`, load via `PluginHost`, manifest round-trips, `market.search` invokes through the host into MockAdapter-backed caps (skip gracefully if target missing — same as plugins tests).
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(app): marketplace wasm guest`.

### Task 10: UI — Marketplace page

**Files:**
- Modify: `ui/src/` — `pages/Marketplace.tsx`, `api.ts` (provider.list/link/plans/sync, market.search/provision), `App.tsx` nav, `vitest` tests
- Test: `ui` vitest cases + `npm run build`

**Interfaces:** Marketplace page: provider cards (link status + token input → `provider.link`), sync button, filter bar (provider, region, min vCPU/RAM/disk, max $/mo), sortable plans table with a Provision action per row → confirm dialog naming provider/plan/price → `market.provision` → link to the job view (existing Jobs page handles approve/gated steps). Token field masked, never echoed back; after linking it shows `linked`, not the token.

- [ ] **Step 1:** failing vitest — filters reduce rows, provision opens confirm, link submits token once and shows linked state (mock fetch).
- [ ] **Step 2–5:** fail → impl → `vitest` + `vite build` green → commit `feat(ui): marketplace page`.

### Task 11: docs + e2e + CI matrix wiring

**Files:**
- Create: `docs/marketplace.md` (link a provider, browse plans, provision flow, cost/gating semantics, cleanup with provider.delete)
- Modify: `docs/plugins.md` (marketplace guest manifest + required_caps reference), `docs/ci.yml` (build `market_plugin` wasm alongside `vps_plugin`), `README.md` (marketplace bullet)
- Test: `crates/remotease-core/tests/marketplace_e2e.rs` — MockAdapter end-to-end: link → sync → search → provision job → approve at `create` gate → inventory row + key_ref + probe-skipped (unreachable tolerated) → `provider.delete` cleanup path.

- [ ] **Step 1:** failing e2e test first.
- [ ] **Step 2–5:** impl docs + e2e → pass → commit `feat(marketplace): docs + e2e`.

---

## Done when

- `remotease serve` boots with marketplace caps + page; agent can "find the cheapest 8GB box on Hetzner and provision it" purely through MCP tools.
- Wasm guest twin provides identical `market.*` under `REMOTEASE_MARKET_AS_PLUGIN=1`.
- Approval gates the spend step; tokens live only as `token:*` refs; audit hashes are redacted-input only.
- `cargo fmt`, `clippy -D warnings`, `cargo test --workspace`, `cargo build --bin market_plugin --target wasm32-wasip1`, `ui` vitest + build all green.

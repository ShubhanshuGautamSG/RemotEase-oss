# Remotease M8 — Trust + hardening: plugin consent, WS tickets, API limits, provider depth, telemetry decision Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close the trust gaps a distributed product cannot ship without: a Wasm plugin's `required_caps` must be *consented to* by the user before activation (re-consent on content change), the session token leaves the WebSocket handshake entirely (single-use tickets), the localhost API gains basic abuse defenses (body caps + per-capability rate limiting), provider coverage grows one adapter (Linode) with honest catalog-staleness surfacing, telemetry lands as an explicit off-by-default decision, and end-user docs exist.

**Architecture:** A `plugin_consents` table in the inventory SQLite DB records `{plugin_id, wasm_sha256, caps_json, granted_at, granted_by}`; `remotease-core`'s boot and install paths gate activation on a matching consent row. `remotease-web` gains `POST /api/ws-ticket` (single-use, 30s TTL, bound to the issuing session token) consumed by `api.wsSocket`. An axum `RequestBodyLimitLayer` plus a registry-level token-bucket rate limiter guard the spine. `remotease-providers` adds a Linode adapter behind the existing `Provider` trait and `market.*` surfaces `catalog_verified_at`/`stale`. `telemetry.enabled` (default false) gates a local-only JSONL event sink — the decision is "no phone-home, opt-in local diagnostics only".

**Tech Stack:** sqlx/SQLite (consent table migration), sha2 (wasm digest), axum + tower `RequestBodyLimit`, wasmtime (existing), `sysinfo`-free manual token bucket, Linode v4 REST API via reqwest (same pattern as Hetzner/Vultr adapters).

**Spec:** `docs/superpowers/specs/2026-10-01-remotease-design.md` — plus M7 state on `shubh/LBI-7` (this branch's base).

## Global Constraints

- Consent is checked **per plugin id + wasm content hash**: a changed `.wasm` (even same id/version) falls back to unconsented — this is the "trust on first use plus upgrade re-consent" model. No signature PKI this milestone; document it as follow-up.
- An unconsented plugin **never executes guest code**: `load_dir` skips registration AND `host.load` for it is deferred to a manifest-only evaluation (manifest eval runs under the existing fuel-capped, host-functions-unavailable context — that is the only execution an unconsented plugin ever gets, and it is required to even know its `required_caps`).
- Agent actors can trigger `plugin.consent`/`plugin.revoke` — they are capabilities like any other, and the user's own agent is a valid operator. `plugin.consent` is `human_only: true` however — an agent must not grant itself capabilities. `plugin.revoke` stays callable by both.
- WS tickets: single-use, 30-second TTL, bound to the authenticated caller, stored in-process (restart invalidates — acceptable). `?token=` stays accepted for non-browser clients but is marked deprecated in `routes.rs` docs; the UI never sends a session token in any WS path again.
- Rate limiting must never break the UI's own burst patterns (page-load capability calls, job polls every 500ms, WS attach) — the default is generous (per-capability, per-actor token bucket: 30 rps burst 60) and applied at the capability-call layer, not HTTP middleware, so `serve` stays simple. Body limit: 1 MiB global via `RequestBodyLimitLayer`, except routes that already take payloads >1 MiB (none today — assert in test).
- Linode adapter follows the exact shape of the existing DO/Hetzner/Vultr adapters — trait impl + plan catalog + curated fallback when unauthenticated. No provider token ever leaves `provider.*` host-side resolution (M3 invariant).
- Telemetry: `telemetry.enabled` default false → the event sink writes `<data-dir>/telemetry/events.jsonl` ONLY when true; events carry `{ts, kind, payload}` with a documented no-secrets/no-payload-values rule (capability names + outcome codes only). The decision doc lives at `docs/telemetry.md`.
- Never touch `.github/workflows/` — `docs/ci.yml`/`docs/release.yml` only.
- Commits: no `--no-verify`, no `git add .`.

## Review Focus

- **Consent bypass surface**: every path that activates a plugin — boot `load_dir`, `install`, any `plugins reload` — must consult the consent store. A plugin whose manifest under-declares `required_caps` and then calls `cap_call` is already denied by the M2 bridge (that invariant must not regress).
- **Consent revocation while running**: `plugin.revoke` must take effect without restart — the capability adapters are unregistered from the registry so subsequent calls 404.
- **WS ticket replay**: a used or expired ticket must 401; a ticket minted for session token A must not auth as token B (trivially true today — one token — but the bind check is the contract).
- **Rate-limit false positives**: the 500ms Terminal job poll + page-load bursts must not trip the limiter at defaults; test a poll loop at UI cadence.
- **Linode unauthenticated catalog**: `market.search` without a linked provider must still return curated Linode plans marked `stale: true` when the verified date is older than the catalog TTL — never silently present stale pricing as live.
- **Telemetry off by default**: with `telemetry.enabled` absent/false, no `telemetry/` dir is created — assert.

---

### Task 1: Plugin consent store + capability-gated activation

**Files:**
- Create: `crates/remotease-inventory/src/plugin_consents.rs` (table + store API)
- Modify: `crates/remotease-inventory/src/lib.rs` (wire migration + re-export), `crates/remotease-core/src/plugins.rs` (consent gate in `load_dir`/`install`), `crates/remotease-platform-caps/src/lib.rs` (register `plugin.list`/`plugin.consent`/`plugin.revoke` caps — or a new `plugin_consent.rs` module), `crates/remotease-core/src/lib.rs` (wire consent store into plugin loading)
- Test: `crates/remotease-inventory/tests/plugin_consents.rs`, `crates/remotease-core/tests/plugin_consent_gate.rs`

**Interfaces:**
- Consumes: `PluginManifest` (`id`, `required_caps` — already wire-stable M2), `Inventory` sqlx pool.
- Produces:
  ```rust
  // remotease-inventory
  pub struct PluginConsent { pub plugin_id: String, pub wasm_sha256: String,
      pub caps_json: String, pub granted_at: i64, pub granted_by: String }
  pub struct PluginConsentStore { /* sqlx pool */ }
  impl PluginConsentStore {
      pub async fn get(&self, plugin_id: &str) -> Result<Option<PluginConsent>>;
      pub async fn grant(&self, c: &PluginConsent) -> Result<()>;
      pub async fn revoke(&self, plugin_id: &str) -> Result<()>;
      pub async fn list(&self) -> Result<Vec<PluginConsent>>;
  }
  pub fn wasm_sha256(path: &Path) -> Result<String>; // hex digest of file bytes

  // platform caps (new module `plugin_admin.rs`):
  // plugin.list{} → {plugins: [{id,name,version,capabilities,required_caps,consented,awaiting_consent}]}
  // plugin.consent{plugin_id} → {granted:true} — human_only
  // plugin.revoke{plugin_id} → {revoked:true}
  ```
- `load_dir` gains a `consents: &PluginConsentStore` param and returns `Vec<PluginInfo>` where `PluginInfo` gains `required_caps: Vec<String>`, `consented: bool`, `awaiting_consent: bool`. A plugin with `required_caps.is_empty()` needs no consent (it can only declare capabilities, not reach back — those are safe to activate). A plugin with non-empty `required_caps` and no matching `(id, sha256)` consent row → `awaiting_consent: true`, NOT registered.
- `install` returns the same gated info: it still validates + copies (install ≠ activate) but reports `awaiting_consent`.
- `plugin.consent` recomputes the sha256 of the plugin's `.wasm` under `plugins_dir` at grant time and stores it; `plugin.revoke` deletes the row AND unregisters the plugin's capability adapters from the registry (the registry needs a `unregister_by_plugin(plugin_id)` or an adapter tag — pick whichever the existing `Registry` supports; if neither, store plugin_id on `PluginCapability` and filter on `list`/`call` — the removed-caps-must-404 property is the requirement).

- [ ] **Step 1: Write the failing tests** — consent store round-trip/migration; `load_dir` with a required-caps plugin and no consent row → `awaiting_consent` and no registered capabilities; same plugin after `plugin.consent` → activates; same plugin with tampered `.wasm` (re-write bytes after consent) → `awaiting_consent` again; `plugin.revoke` on a loaded plugin → its capabilities 404; `plugin.consent` as `Actor::Agent` → `permission_denied` (human_only).

- [ ] **Step 2: Run to fail** — `cargo test -p remotease-inventory plugin_consents -p remotease-core plugin_consent_gate`

- [ ] **Step 3: Implement** — migration (`CREATE TABLE plugin_consents(plugin_id TEXT PRIMARY KEY, wasm_sha256 TEXT NOT NULL, caps_json TEXT NOT NULL, granted_at INTEGER NOT NULL, granted_by TEXT NOT NULL)`), store, caps, `load_dir`/`install` gating, unregister path.

- [ ] **Step 4: Verify** — tests pass; `cargo clippy` clean.

- [ ] **Step 5: Commit** — `feat(plugins): consent-gated activation for required_caps plugins`

### Task 2: Plugins UI page — consent UX

**Files:**
- Create: `ui/src/pages/Plugins.tsx`
- Modify: `ui/src/App.tsx` (nav + view), `ui/src/api.ts` (`pluginList`, `pluginConsent`, `pluginRevoke` calls + `PluginInfo` type update)
- Test: `ui/src/pages/Plugins.test.tsx`

**Interfaces:**
- Consumes: Task-1 `plugin.list`/`plugin.consent`/`plugin.revoke` API rows.
- Produces: a Plugins page: table of installed plugins with name/version/capabilities/**required_caps** rendered as per-capability badges; `awaiting_consent` rows get an "Approve capabilities" button (with the required_caps listed inline so the user sees what they're granting); `consented` rows get "Revoke". Agent-shell note: a one-line hint that plugins with no `required_caps` activate immediately.

- [ ] **Step 1: Write the failing tests** — renders awaiting-consent plugin with caps listed; approve calls `pluginConsent` and refreshes; revoke calls `pluginRevoke`; no-required_caps plugin shows "active".

- [ ] **Step 2: Run to fail** — `cd ui && npx vitest run src/pages/Plugins`

- [ ] **Step 3: Implement** the page + api.ts wiring + nav.

- [ ] **Step 4: Verify** — `npm run test`, `npm run build` clean.

- [ ] **Step 5: Commit** — `feat(ui): plugins page with capability-consent UX`

### Task 3: WS session tickets — session token leaves the handshake

**Files:**
- Modify: `crates/remotease-web/src/routes.rs` (`POST /api/ws-ticket` + ticket validation on `/ws/*`), `crates/remotease-web/src/lib.rs`, `ui/src/api.ts` (`wsSocket` mints a ticket first)
- Test: `crates/remotease-web/tests/ws_ticket.rs`, `ui/src/api.test.ts` (or extend an existing api test)

**Interfaces:**
- Produces:
  ```rust
  // POST /api/ws-ticket (bearer-authed) → {ticket: "<ulid>"}
  // Ticket { token_id hash or bound secret, expires_at, used: AtomicBool }
  // /ws/{shells,jobs}/... accepts ?ticket=<t> → 401 if used/expired/unknown
  ```
- `wsSocket(path)` becomes async: `await api.wsTicket()` then `new WebSocket(ws-url?ticket=…)`. The `Sec-WebSocket-Protocol` token offering is REMOVED from the UI (the marker subprotocol negotiation may stay for future typed channels — the token never travels). Every callsite of `api.shellSocket`/`jobSocket`/`wsSocket` updates (Terminal, Jobs pages — they are already in async contexts or become `void`-wrapped async IIFEs).

- [ ] **Step 1: Write the failing tests** — mint ticket → WS upgrade succeeds; same ticket twice → 401; ticket after TTL → 401; no ticket and no token → 401; `?token=` still works (documented compat).

- [ ] **Step 2: Run to fail** — `cargo test -p remotease-web ws_ticket`

- [ ] **Step 3: Implement** — `TicketStore { Mutex<HashMap<String, Ticket>> }` (sweep on mint), route, ws-auth extractor accepting ticket-or-token, UI wsSocket rewrite.

- [ ] **Step 4: Verify** — tests + vitest + build clean; a live `sh` terminal still opens (manual or the existing e2e harness).

- [ ] **Step 5: Commit** — `feat(web): single-use WS tickets replace session-token handshake`

### Task 4: API hardening — body cap + capability rate limiter

**Files:**
- Modify: `crates/remotease-web/src/routes.rs` (`RequestBodyLimitLayer`), `crates/remotease-registry/src/lib.rs` or a new `remotease-registry/src/ratelimit.rs` (token bucket in `Registry::call`)
- Test: `crates/remotease-web/tests/body_limit.rs`, `crates/remotease-registry/tests/ratelimit.rs`

**Interfaces:**
- `Registry::call(actor, name, input)` consults `RateLimiter::check(actor_id, cap_name)` → `CapabilityError::RateLimited` (new variant → HTTP 429 with `retry_after_ms` in details) before dispatch.
- `RateLimiter::new(rate_per_sec, burst)` — one bucket per `(actor, capability)` pair; defaults 30 rps / burst 60; `RegistryBuilder::with_rate_limit(Option<…>)` for tests/config (`remotease.rate_limit_per_sec`, `remotease.rate_limit_burst` config keys, 0/unset = disabled? — decide: default ON at generous values per the constraint, config can raise/lower/disable).

- [ ] **Step 1: Write the failing tests** — over-limit calls → `RateLimited` with `retry_after_ms`; under-limit burst passes; a 500ms-cadence loop for 60s-equivalent (virtual time — inject a `now: Fn() -> Instant` or step the bucket manually) never trips; oversized POST body → 413.

- [ ] **Step 2: Run to fail** — `cargo test -p remotease-registry ratelimit -p remotease-web body_limit`

- [ ] **Step 3: Implement.**

- [ ] **Step 4: Verify.**

- [ ] **Step 5: Commit** — `feat(api): body-size cap + per-capability rate limiting`

### Task 5: Linode provider adapter + catalog staleness honesty

**Files:**
- Create: `crates/remotease-providers/src/linode.rs` (adapter), extend `crates/remotease-providers/src/catalog.rs` (`verified_at`/`stale`)
- Modify: `crates/remotease-providers/src/lib.rs` (register `linode`), `crates/apps/remotease-app-marketplace` (no change if adapter-detected — check), marketplace UI if provider list is hardcoded (check `ui/src/pages/Marketplace.tsx`)
- Test: `crates/remotease-providers/tests/linode.rs`, catalog staleness test

**Interfaces:**
- Consumes: existing `Provider` trait + `TokenSource` (host-side token resolution — the M3 invariant: refs, never values).
- Produces: `linode` entries in `provider.catalog`, `market.search`, gated `market.provision`/`market.destroy`; `catalog_verified_at` (unix ts, per provider) and `stale: verified_at older than 30 days or absent` on every catalog/search row.

- [ ] **Step 1: Write the failing tests** — Linode adapter: list/regions/types parsing against fixture JSON (no network — mirror the Vultr/Hetzner test pattern), unauthenticated `market.search` returns curated Linode plans marked `stale`, `provider.create`/`destroy` lifecycle against a mock http layer (same pattern as existing adapters).

- [ ] **Step 2: Run to fail** — `cargo test -p remotease-providers linode`

- [ ] **Step 3: Implement** — adapter + curated plans (shared-CPU nanode/g6 tiers with honest `verified_at` = plan-authoring date) + staleness flag.

- [ ] **Step 4: Verify.**

- [ ] **Step 5: Commit** — `feat(providers): Linode adapter + catalog staleness flagging`

### Task 6: Telemetry decision — opt-in local event sink

**Files:**
- Create: `crates/remotease-core/src/telemetry.rs` (`TelemetrySink` writing JSONL), `docs/telemetry.md`
- Modify: `crates/remotease-core/src/config.rs` (`telemetry.enabled`, `REMOTEASE_TELEMETRY` env), `crates/remotease-core/src/lib.rs` (wire sink — emit `capability_outcome` events at the registry boundary if reachable, else at job finish)
- Test: `crates/remotease-core/tests/telemetry.rs`

**Interfaces:**
- `TelemetrySink::new(data_dir, enabled)` → `emit(kind, fields)` appends `{ts,kind,...fields}` JSONL to `<data-dir>/telemetry/events.jsonl`; disabled → no file, no dir, no-op. Emit points (minimal, high-value): `job_finished{capability,state}` and `capability_error{capability,code}` — names + codes only, NEVER input payloads, secret refs, IPs, or hostnames. `docs/telemetry.md` states the decision (no remote collection; opt-in local diagnostics for bug reports; what's emitted and what can never be).

- [ ] **Step 1: Write the failing tests** — disabled → no dir/file; enabled → JSONL lines parse and contain only allowed keys; a job finish emits exactly one event.

- [ ] **Step 2: Run to fail** — `cargo test -p remotease-core telemetry`

- [ ] **Step 3: Implement** sink + config + wire + doc.

- [ ] **Step 4: Verify.**

- [ ] **Step 5: Commit** — `feat(core): opt-in local telemetry sink + decision doc`

### Task 7: End-user docs — install → first run → plugins/trust → troubleshooting

**Files:**
- Create: `docs/getting-started.md`, `docs/plugins.md`, `docs/troubleshooting.md`, update `docs/telemetry.md` cross-links
- Modify: `README.md` (install/run quickstart, links out to docs)
- Test: `docs/` needs no tests — run a docs link check manually (paths referenced exist)

**Interfaces:** Documents the shipped surface: single binary (`remotease serve --print-token`), desktop shell (M6), onboarding wizard (M7), plugins + consent model (M8 T1–T2), WS tickets (M8 T3), cli.bootstrap (M7), approval-gated jobs (M1), remote shells (M5), provider marketplace + staleness (M3/M8 T5).

- [ ] **Step 1: Write the docs** — getting-started (install binary per OS, `serve --print-token`, token gate, onboarding), plugins (install, consent model, `required_caps`, revoke, authoring pointer to M2 docs), troubleshooting (token rejected, plugin awaiting consent, job interrupted after restart, cli.bootstrap offline, keychain fallback).

- [ ] **Step 2: Verify** — every referenced file/command/route actually exists in the codebase (grep); README links resolve.

- [ ] **Step 3: Commit** — `docs: end-user guide — install, plugins+consent, troubleshooting`

---

## Execution contract recap (for implementers)

- One task = one logical change; failing test first; verify; commit; push to `origin shubh/LBI-8` (base `shubh/LBI-7`).
- Read only your task's section + Global Constraints; earlier tasks' interfaces exist in the codebase already.
- Report `status`, `base_sha`, `head_sha`, `tests_summary`, `concerns`.

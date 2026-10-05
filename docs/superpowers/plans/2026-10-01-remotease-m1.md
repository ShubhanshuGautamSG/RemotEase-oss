# Remotease M1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the Remotease core platform (capability spine, secrets, SSH, jobs, inventory, web+MCP surfaces, agent shell) plus the in-tree `vps` app delivering the golden path: import → dry-run harden → approve → verify → SSH profile.

**Architecture:** Single Rust workspace binary. All work funnels through a `Capability` registry invoked identically by the HTTP API (human actor) and the MCP server (agent actor). Secrets are age-encrypted and only ever referenced by opaque strings. The `vps` app registers capabilities and consumes services only through the registry — the same boundary Wasm plugins will use in M2.

**Tech Stack:** Rust stable + tokio + axum + sqlx/SQLite + russh + age + schemars + portable-pty + rmcp; React + Vite + xterm.js embedded via rust-embed.

**Spec:** `docs/superpowers/specs/2026-10-01-remotease-design.md`

## Global Constraints

- Rust stable; workspace layout exactly as spec §11 (`crates/remotease-*`, `crates/apps/remotease-app-vps`, `ui/`).
- HTTP API binds `127.0.0.1` only; session token required on every `/api/*` call and WS upgrade.
- No secret material in logs, audit rows, capability outputs, API responses, or the agent context doc — refs only (`{kind}:{ulid}`, e.g. `ssh_key:01J…`).
- Host-key pinning enforced on every SSH connection; fingerprint mismatch is a hard error.
- Lockout rule: a hardening job never executes a lockout step (disable root/password login) until a second connection using the NEW credentials has been verified.
- Async everywhere (`tokio`); no blocking calls on the runtime.
- `Actor` enum is the only identity: `Actor::Human` | `Actor::Agent(String)` (session id). Audit rows record `actor`, `capability`, `input_hash` (SHA-256 of canonical JSON input), `outcome`, `ts`. Inputs are hashed, never stored raw.
- Destructive capabilities (`flags.destructive == true`) execute only inside a job with an approval checkpoint.

## Review Focus

Inputs/conditions the spec implies that could bite users — each pinned to a task:

1. **First login uses a password, later logins use keys.** `SshPool` must support password auth for import and key auth post-harden. → Task 5 step adds a password-auth test against the in-process russh server.
2. **Abort path leaves the box reachable.** If new-key verification fails mid-harden, the job must stop before any lockout step and report — never strand the user. → Task 9 test: verify-failure aborts before lockout steps run.
3. **Secret leakage through the agent.** Agent-invoked `ssh.exec` and context docs must contain refs, never material. → Task 8 test: MCP tool call returns output but agent never receives resolved secrets; Task 11 test: context doc contains no secret values.
4. **Shell injection via recipe interpolation.** Recipe steps interpolate user data (`ssh_user`, `name`) into remote commands. → Task 9 test: hostile `name` (`a'; rm -rf / #`) is single-quoted/escaped in rendered commands.
5. **Restart mid-job.** Machine sleeps/restarts during a 4-minute harden. → Task 6 test: pending job resumes (or is marked `interrupted` and resumable) after store reopen.
6. **Host-key MITM after first connect.** Second connection presenting a different host key must hard-fail and surface the change to the user. → Task 5 test.

---

### Task 1: Workspace scaffold + config + core boot

**Files:**
- Create: `Cargo.toml` (workspace), `crates/remotease-core/Cargo.toml`, `crates/remotease-core/src/main.rs`, `crates/remotease-core/src/config.rs`
- Test: `crates/remotease-core/tests/config.rs`

**Interfaces:**
- Produces: `Config { data_dir: PathBuf, bind: SocketAddr /* default 127.0.0.1:7480 */, session_token: String }`, `Config::load(path: Option<&Path>) -> Result<Config>`; `main()` parses `--config`, `--data-dir`, `--print-token` via clap, initializes `tracing_subscriber`, loads Config, prints `listening on http://{bind}` + token notice.

- [ ] **Step 1: Write the failing test** — `config.rs` test: `Config::load` on a nonexistent path returns defaults with a freshly generated `session_token` (len ≥ 32); second `load` on the same file reuses the persisted token; `bind` defaults to `127.0.0.1:7480`.
- [ ] **Step 2: Run** `cargo test -p remotease-core` — expect compile failure (no `config` module).
- [ ] **Step 3: Implement** `config.rs`: serde-JSON config file at `{data_dir}/config.json`; generate `session_token` via `rand` (32 bytes, hex) on first run; create `data_dir` with `0o700` on unix.
- [ ] **Step 4: Run** `cargo test -p remotease-core` — PASS.
- [ ] **Step 5: Implement** `main.rs` boot skeleton (clap parse, tracing init, load config, log bind addr, `tokio::signal::ctrl_c` graceful shutdown stub).
- [ ] **Step 6: Commit** `git add -A && git commit -m "feat(core): workspace scaffold, config, boot skeleton"`.

### Task 2: Secrets service (age-encrypted store)

**Files:**
- Create: `crates/remotease-secrets/Cargo.toml`, `src/lib.rs`, `src/store.rs`
- Test: `crates/remotease-secrets/tests/store.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct SecretRef(pub String);            // opaque, e.g. "ssh_key:01J8X4…"
  pub struct SecretStore { /* age identity + blob file */ }
  impl SecretStore {
      pub fn open(dir: &Path, passphrase: &SecretString) -> Result<Self>;
      pub fn put(&mut self, kind: SecretKind, material: &[u8]) -> Result<SecretRef>;
      pub fn list(&self) -> Vec<SecretMeta>;   // ref, kind, created_at — NO material
      pub fn delete(&mut self, r: &SecretRef) -> Result<()>;
      // crate-private to platform: resolve. Exposed only via the `resolver` feature.
      pub(crate) fn resolve(&self, r: &SecretRef) -> Result<Zeroizing<Vec<u8>>>;
  }
  ```
- Consumes: nothing from other crates.

- [ ] **Step 1: Failing test** — round-trip: `put` → `list` shows meta only → `resolve` returns identical bytes; `resolve` on a deleted ref errors; opening the store with a wrong passphrase errors (not panics).
- [ ] **Step 2:** Run `cargo test -p remotease-secrets` — FAIL (no store).
- [ ] **Step 3: Implement** — single age-encrypted file `secrets.age` in data dir (mode `0o600`); index kept inside the encrypted blob; refs are `{kind}:{ulid}`; `resolve` feature-gated (`--features resolver`) so only `remotease-ssh`/exec code can see material.
- [ ] **Step 4:** Run tests — PASS.
- [ ] **Step 5: Commit** `"feat(secrets): age-encrypted store with opaque refs"`.

### Task 3: Inventory + scoped app store (SQLite)

**Files:**
- Create: `crates/remotease-inventory/Cargo.toml`, `src/lib.rs`, `src/vps.rs`, `src/kv.rs`, `migrations/0001_init.sql`
- Test: `crates/remotease-inventory/tests/vps.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct Inventory { pool: SqlitePool }
  pub struct Vps { id: i64, name: String, provider: Option<String>, ip: IpAddr,
                   ssh_port: u16, ssh_user: String, key_ref: Option<SecretRef>,
                   password_ref: Option<SecretRef>, host_key_fp: Option<String>,
                   status: VpsStatus }
  impl Inventory {
      pub async fn open(path: &Path) -> Result<Self>;      // runs migrations
      pub async fn add_vps(&self, v: NewVps) -> Result<Vps>;
      pub async fn get_vps(&self, id: i64) -> Result<Vps>;
      pub async fn list_vps(&self) -> Result<Vec<Vps>>;
      pub async fn set_status(&self, id: i64, s: VpsStatus) -> Result<()>;
      pub async fn set_host_key(&self, id: i64, fp: &str) -> Result<()>;
      pub fn kv(&self, app_id: &str) -> AppKv;             // scoped store
  }
  ```
- Also creates shared tables `jobs` and `audit` (per spec §6) since they live in the same DB file.
- Consumes: `SecretRef` from remotease-secrets (stored as TEXT).

- [ ] **Step 1: Failing test** — add/get/list round-trip; `kv("a").set("k",1)` invisible to `kv("b")`; migration is idempotent (`open` twice).
- [ ] **Step 2:** Run — FAIL.
- [ ] **Step 3: Implement** migration `0001_init.sql` (tables: `vps`, `jobs`, `audit`, `app_kv` exactly per spec §6) + CRUD.
- [ ] **Step 4:** Run — PASS.
- [ ] **Step 5: Commit** `"feat(inventory): sqlite store, vps table, scoped app kv"`.

### Task 4: Capability registry + audit

**Files:**
- Create: `crates/remotease-registry/Cargo.toml`, `src/lib.rs`, `src/capability.rs`, `src/registry.rs`, `src/audit.rs`
- Test: `crates/remotease-registry/tests/registry.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum Actor { Human, Agent(String) }
  pub struct CapabilityFlags { pub destructive: bool, pub human_only: bool, pub long_running: bool }
  pub struct CapabilitySchema { pub input: Value, pub output: Value }  // JSON Schema
  pub struct CallCtx { pub actor: Actor, pub registry: Registry, pub inventory: Inventory,
                       pub secrets: Arc<SecretStore>, pub jobs: JobsHandle }
  #[async_trait] pub trait Capability: Send + Sync {
      fn name(&self) -> &'static str;
      fn schema(&self) -> CapabilitySchema;
      fn flags(&self) -> CapabilityFlags;
      async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError>;
  }
  impl Registry {
      pub fn register(&self, cap: Arc<dyn Capability>);
      pub async fn invoke(&self, actor: Actor, name: &str, input: Value) -> Result<Value, CapabilityError>;
      pub fn list(&self, actor: &Actor) -> Vec<CapabilityMeta>;  // agents see no human_only
  }
  ```
- `invoke` order: lookup → `human_only`/actor check → `jsonschema` validate input → `cap.call` → write audit row → return.
- Consumes: Tasks 2, 3. Jobs handle is stubbed until Task 6 (define the `JobsHandle` trait here; jobs crate implements it).

- [ ] **Step 1: Failing test** — register a `EchoCap`; `invoke(Human,"echo",{"x":1})` returns input; `invoke(Agent("s1"),"echo",...)` also works; a `human_only` cap invoked by agent errors `PermissionDenied`; schema-invalid input errors `InvalidInput`; every invoke writes exactly one audit row with hashed input (assert raw secret-ish string absent from `audit` table).
- [ ] **Step 2:** Run — FAIL.
- [ ] **Step 3: Implement** registry + audit writer.
- [ ] **Step 4:** Run — PASS.
- [ ] **Step 5: Commit** `"feat(registry): capability spine with actor auth + audit"`.

### Task 5: SSH service (russh pool + host-key pinning + password auth)

**Files:**
- Create: `crates/remotease-ssh/Cargo.toml`, `src/lib.rs`, `src/pool.rs`, `src/client.rs`, `src/testserver.rs` (test-only in-process russh server)
- Test: `crates/remotease-ssh/tests/exec.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct SshPool { /* per-vps connection cache */ }
  pub struct ExecOutput { pub stdout: String, pub stderr: String, pub exit: u32 }
  impl SshPool {
      pub fn new(secrets: Arc<SecretStore>, inventory: Inventory) -> Self;
      pub async fn exec(&self, vps_id: i64, cmd: &str) -> Result<ExecOutput, SshError>;
      pub async fn verify_probe(&self, vps_id: i64) -> Result<() , SshError>; // second-conn check
  }
  ```
- Auth resolution: `key_ref` → key auth; else `password_ref` → password auth (import path). Secrets resolved via `secrets.resolve` (crate is the only `resolver`-feature consumer).
- Host key: first connect stores `host_key_fp`; later connects compare → mismatch returns `SshError::HostKeyChanged{expected, got}`.
- Consumes: Tasks 2, 3.

- [ ] **Step 1: Failing test** — start in-process russh server (`src/testserver.rs`: accepts a known password + known pubkey, `exec` runs a tiny allowlisted echo/uname handler); `exec` returns stdout+exit; password auth works; key auth works; host-key mismatch errors `HostKeyChanged`.
- [ ] **Step 2:** Run — FAIL.
- [ ] **Step 3: Implement** pool + client + test server.
- [ ] **Step 4:** Run — PASS.
- [ ] **Step 5: Commit** `"feat(ssh): russh pool, key+password auth, host-key pinning"`.

### Task 6: Jobs runner (durable, checkpointed, approval-gated)

**Files:**
- Create: `crates/remotease-jobs/Cargo.toml`, `src/lib.rs`, `src/runner.rs`, `src/store.rs`
- Test: `crates/remotease-jobs/tests/runner.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct JobId(pub i64);
  pub enum JobState { Queued, Running, AwaitingApproval{step:String}, Done, Failed{error:String}, Interrupted }
  pub trait JobHandler: Send + Sync { async fn run(&self, ctx: JobCtx) -> Result<Value>; }
  pub struct JobCtx { pub store: JobStore, pub log: JobLog, /* checkpoint API */ }
  impl Jobs {
      pub async fn submit(&self, handler: Arc<dyn JobHandler>, meta: JobMeta) -> Result<JobId>;
      pub async fn approve(&self, id: JobId) -> Result<()>;
      pub fn stream(&self, id: JobId) -> broadcast::Receiver<JobEvent>;  // log lines + state changes
      pub async fn resume_pending(&self);                                // called at boot
  }
  ```
- `JobMeta { capability: String, input_hash: String, actor: Actor, requires_approval: bool }`; `JobCtx::checkpoint(name)` pauses at `AwaitingApproval` when `requires_approval` and step is flagged destructive by the handler.
- Consumes: Task 3 (`jobs` table), Task 4 (`Actor`).

- [ ] **Step 1: Failing test** — submit a handler that logs + checkpoints at `["lockout"]` with `requires_approval=true`: assert state `AwaitingApproval` → `approve` → `Done`; a `requires_approval=false` job runs to `Done` without pausing; reopen the store mid-`Queued` job → `resume_pending` marks/continues it (assert no `Queued` rows left).
- [ ] **Step 2:** Run — FAIL.
- [ ] **Step 3: Implement** runner (tokio task per job, broadcast channel for events, checkpoint rows in `jobs.checkpoint`).
- [ ] **Step 4:** Run — PASS.
- [ ] **Step 5: Commit** `"feat(jobs): durable checkpointed job runner with approval gates"`.

### Task 7: Web surface (axum API + embedded UI shell)

**Files:**
- Create: `crates/remotease-web/Cargo.toml`, `src/lib.rs`, `src/routes.rs`, `src/ws.rs`, `ui/` scaffold (Vite+React, single placeholder page for now)
- Modify: `crates/remotease-core/src/main.rs` (wire services + serve)
- Test: `crates/remotease-web/tests/api.rs`

**Interfaces:**
- Routes:
  - `GET /api/health` → `{ok:true}` (no auth)
  - `GET /api/capabilities` → registry `list(Human)`
  - `POST /api/cap/:name` `{input: Value}` → `invoke(Human, ...)`
  - `GET /api/jobs`, `GET /api/jobs/:id`
  - `POST /api/jobs/:id/approve`
  - `WS /ws/jobs/:id` → streams `JobEvent`s
  - `GET /` + static → embedded SPA (`rust-embed` of `ui/dist`, dev-mode proxy to Vite)
- Auth: `Authorization: Bearer <session_token>` on all `/api/*` and WS; localhost bind only.
- Consumes: Tasks 1–6.

- [ ] **Step 1: Failing test** — `axum::Router` built with test services; request without token → 401; `POST /api/cap/echo` with token returns the echo and writes an audit row for `Human`.
- [ ] **Step 2:** Run — FAIL.
- [ ] **Step 3: Implement** routes + auth middleware + embed.
- [ ] **Step 4:** Run — PASS.
- [ ] **Step 5: Wire `main.rs`**: `remotease serve` opens DB, services, registry (registers nothing yet), binds, prints URL+token hint.
- [ ] **Step 6: Commit** `"feat(web): axum api, bearer auth, embedded ui shell"`.

### Task 8: MCP server (agent surface)

**Files:**
- Create: `crates/remotease-mcp/Cargo.toml`, `src/lib.rs`, `src/server.rs`
- Test: `crates/remotease-mcp/tests/server.rs`

**Interfaces:**
- `McpServer::new(registry, inventory)`; exposes each non-`human_only` capability as an MCP tool named exactly `cap.name` (tool description from capability meta); tool `call` → `invoke(Actor::Agent(session_id), ...)`.
- Transport: stdio (primary — spawned CLIs attach directly) per `rmcp` docs.

- [ ] **Step 1: Failing test** — list tools via in-process rmcp client: `human_only` cap absent; call `echo` → returns result; audit row shows `Agent` actor; capability returning a `SecretRef` string passes through verbatim but resolved material never appears (assert no known test-secret bytes in serialized response).
- [ ] **Step 2:** Run — FAIL.
- [ ] **Step 3: Implement** server.
- [ ] **Step 4:** Run — PASS.
- [ ] **Step 5: Commit** `"feat(mcp): capabilities exposed as mcp tools"`.

### Task 9: Recipe engine + `vps.harden`

**Files:**
- Create: `crates/apps/remotease-app-vps/Cargo.toml`, `src/lib.rs`, `src/recipe.rs`, `src/harden.rs`, `recipes/ubuntu-harden.yml`
- Test: `crates/apps/remotease-app-vps/tests/recipe.rs`, `tests/harden.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct Recipe { name: String, version: String, checksum: String, steps: Vec<Step> }
  pub struct Step { name: String, check: Option<String>, run: String, verify: Option<String>, destructive: bool }
  impl Recipe { pub fn load(bytes: &[u8]) -> Result<Recipe>; pub fn render(&self, vars: &Vars) -> Vec<RenderedStep>; }
  // capability: vps.harden(vps_id, dry_run?) -> job
  ```
- `recipes/ubuntu-harden.yml` steps (in order): `create_user` (sudo deploy user), `install_pubkey`, `ufw` (default deny + allow ssh port), `fail2ban`, `unattended_upgrades`, `verify_new_login` (`verify_new_login` is a job-level verify step using `SshPool::verify_probe`), then `lockout` (disable root + password SSH).
- Interpolation: `{{user}}`, `{{ssh_port}}` etc. via shell-escaped single-quoting helper `shq(s)`.
- Job handler: dry-run returns rendered commands without executing; real run executes each step via `ssh.exec`, checks `check`/`verify`, and `JobCtx::checkpoint`s before `verify_new_login`→`lockout` boundary. Abort path: any failed step before `lockout` → job `Failed`, box untouched in its prior state; if `verify_new_login` fails → `Failed` with explicit "still reachable as root" message.

- [ ] **Step 1: Failing test (parser+render)** — load `ubuntu-harden.yml`: assert step order has `verify_new_login` strictly before `lockout`; checksum stable; rendered `create_user` for hostile `name="a'; rm -rf / #"` contains only quoted/escaped occurrences (assert `rm -rf` never appears unquoted).
- [ ] **Step 2:** Run — FAIL.
- [ ] **Step 3: Implement** `recipe.rs` + recipe YAML.
- [ ] **Step 4:** Run parser tests — PASS.
- [ ] **Step 5: Failing test (harden job)** — drive the job against the Task-5 in-process server with a fake shell state (scripted responses): dry-run returns command list and runs nothing; real run pauses `AwaitingApproval` at `lockout`; `verify_new_login` failure path aborts with lockout steps never executed.
- [ ] **Step 6:** Run — FAIL.
- [ ] **Step 7: Implement** `harden.rs` handler.
- [ ] **Step 8:** Run — PASS.
- [ ] **Step 9: Commit** `"feat(app-vps): hardening recipe engine + vps.harden job"`.

### Task 10: `vps.import`, `vps.probe`, `vps.profile.write`

**Files:**
- Create/Modify: `crates/apps/remotease-app-vps/src/import.rs`, `src/profile.rs`, `src/lib.rs` (register all four caps)
- Test: `crates/apps/remotease-app-vps/tests/import.rs`, `tests/profile.rs`

**Interfaces:**
- `vps.import{ip, ssh_port?, root_password, name?}` → probe via SSH password auth (`uname -sm`, distro id, listening ports) → `secrets.put(password)` → `inventory.add_vps` → returns `Vps` (no password field).
- `vps.probe{vps_id}` → refreshes status + host key.
- `vps.profile.write{vps_id, alias?}` → renders `~/.ssh/config.d/remotease-<name>` Include-ready block `Host remotease-<name>` → writes via `dirs::home_dir()`, keys under `~/.remotease/keys/` (materialized there at write time from secrets — the one sanctioned place key files exist, `0o600`).

- [ ] **Step 1: Failing test** — import against in-process server: inventory row exists with `password_ref` set and raw password absent from DB dump; profile.write produces a file whose content matches a golden fixture and whose perms are `0o600`.
- [ ] **Step 2:** Run — FAIL.
- [ ] **Step 3: Implement** import/probe/profile.
- [ ] **Step 4:** Run — PASS.
- [ ] **Step 5: Register** all four caps in `lib.rs` `pub fn register(registry:&Registry)`; wire into `main.rs`.
- [ ] **Step 6: Commit** `"feat(app-vps): import, probe, ssh profile write"`.

### Task 11: Agent shell (PTY + context bootstrap)

**Files:**
- Create: `crates/remotease-shell/Cargo.toml`, `src/lib.rs`, `src/pty.rs`, `src/context.rs`
- Modify: `crates/remotease-web/src/routes.rs` (`POST /api/shells`, `WS /ws/shells/:id`)
- Test: `crates/remotease-shell/tests/shell.rs`

**Interfaces:**
- `ShellManager::open(cli: CliKind /* Claude|Devin|Aider|Sh */, cwd: &Path) -> ShellId`; writes `~/.remotease/context.md` (inventory names/statuses, installed apps, recent jobs — built from `inventory.list_vps()` + `app_kv`, never secrets) and an MCP client config fragment; spawns the CLI under `portable-pty` with `cwd` set and env `REMOTEASE_MCP_CONFIG`; WS bridges xterm.js ↔ pty.
- If the requested CLI binary is absent → capability error `CliNotInstalled{name, install_hint}` (no auto-install in M1; surface the hint in UI).

- [ ] **Step 1: Failing test** — `context.md` contains the imported VPS name and explicitly does NOT contain a known test secret string; opening a `Sh` shell and writing `echo hi` through the pty round-trips `hi`; `CliKind::Claude` with binary absent → `CliNotInstalled`.
- [ ] **Step 2:** Run — FAIL.
- [ ] **Step 3: Implement** shell manager + context generator + routes.
- [ ] **Step 4:** Run — PASS.
- [ ] **Step 5: Commit** `"feat(shell): pty agent shell with context bootstrap + mcp wiring"`.

### Task 12: UI (React SPA)

**Files:**
- Create/Modify: `ui/` (Vite + React + TS): `src/pages/Inventory.tsx`, `src/pages/Import.tsx`, `src/pages/JobView.tsx`, `src/pages/Terminal.tsx`, `src/api.ts`
- Test: `ui/src/pages/*.test.tsx` (vitest)

**Interfaces:**
- Views: Inventory list (name/ip/status), Import form (ip/port/root password — warning that it's stored encrypted), Job view (log stream via WS, rendered-recipe preview on dry-run, Approve button at checkpoints), Terminal (xterm.js + CLI picker).
- API client injects the bearer token (entered once on first open, stored in `localStorage`).

- [ ] **Step 1: Scaffold** `vite create` React-TS + vitest; `api.ts` typed client matching Task-7 routes.
- [ ] **Step 2: Failing tests** — `Import` submits `POST /api/cap/vps.import` shape; `JobView` renders `AwaitingApproval` banner when job state is `awaiting`.
- [ ] **Step 3: Implement** pages.
- [ ] **Step 4:** `npm run test` + `npm run build` — PASS; `rust-embed` picks up `ui/dist`.
- [ ] **Step 5: Commit** `"feat(ui): inventory/import/job/terminal views"`.

### Task 13: E2E golden path + CI

**Files:**
- Create: `crates/remotease-core/tests/e2e.rs`, `scripts/fake-vps.Dockerfile`, `.github/workflows/ci.yml`
- Test: `crates/remotease-core/tests/e2e.rs`

**Interfaces:**
- E2E: if docker is available, launch an `openssh-server`-based Ubuntu container with root password; else fall back to an extended in-process russh server emulating hardening state transitions. Drive the real binary via HTTP: import → `vps.harden` dry-run → submit → approve → assert lockout ordering + profile file exists.

- [ ] **Step 1: Write the E2E test** per above.
- [ ] **Step 2:** Run — fix integration gaps until PASS.
- [ ] **Step 3: CI workflow** — `fmt --check`, `clippy -D warnings`, `cargo test` on `ubuntu-latest`; `ui/` `npm ci && npm run test && npm run build`.
- [ ] **Step 4: Commit** `"test: e2e golden path + ci"`.

## Self-review notes

- Spec coverage: §4 components → Tasks 1–8, 11; `vps` app §7 → Tasks 9–10; UI §7 → Task 12; security §8 (lockout, pinning, localhost, audit) → Tasks 4,5,7,9; testing §10 → Tasks 5,9,13; E2E → Task 13.
- Deferred to M2+ per spec: wasmtime plugin host, marketplace, code-server app, Windows/macOS CI matrix.

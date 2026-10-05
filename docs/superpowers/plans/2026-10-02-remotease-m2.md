# Remotease M2 — Wasm Plugin Host + SDK Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** External sub-apps as wasm32-wasip1 plugins that provide and consume capabilities through the same registry spine as the UI and agent — proven by migrating the `vps` app with its public interface unchanged.

**Architecture:** Two new crates — `remotease-plugin-sdk` (guest side, compiled to wasm32-wasip1) and `remotease-plugins` (host side, wasmtime). A plugin exports `remotease_manifest`/`remotease_invoke`/`remotease_alloc`; the host supplies `remotease.*` imports (`cap_call`, `kv_*`, `job_*`, `log`) that bridge into `CallCtx` services. Plugin capabilities register as `PluginCapability` adapters — callers (UI, MCP, other plugins) cannot tell a plugin cap from a native one. To migrate `vps` honestly, the services it reaches via handles today (`SshPool`, `Inventory`, `SecretStore`) are first exposed as platform capabilities, then the app reroutes through `cap_call`.

**Tech Stack:** wasmtime (async support), wasm32-wasip1 guest target, serde_json over guest linear memory, existing registry/secrets/inventory/ssh/jobs crates.

**Spec:** `docs/superpowers/specs/2026-10-01-remotease-design.md` (§2 apps-are-tenants, §12 milestone M2)

## Global Constraints

- Localhost-only API + bearer token; no secret material in logs/audit/API/context docs (input JSON is hashed into audit, never stored raw — same rule applies to `secrets.put` inputs).
- `Actor::{Human,Agent}` is the only identity. A plugin is an implementation detail, never an actor: a capability call carries the *caller's* actor regardless of how many plugins it hops through.
- Host-key pinning and the lockout rule (never disable old access until new creds verified on second connection) are unchanged invariants.
- Destructive ops only inside approval-gated jobs — plugin capabilities with `destructive: true` run through the same `requires_approval`/`checkpoint` machinery as native ones.
- Plugins get no filesystem, no network, no ambient authority: the only outward door is `remotease.*` host functions. Keys can *enter* a plugin only as `secrets.put` input values; they come back out only as `SecretRef`s.
- `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` stay green after every task.

## Review Focus

Inputs the spec implies but no test would otherwise exercise — each gets a test in the owning task:

- **Malformed/wrong-ABI wasm**: a `.wasm` that exports nothing, a text file renamed `.wasm`, a module exporting `remotease_manifest` that returns a pointer outside guest memory → clean load error, binary keeps serving.
- **Guest trap / infinite loop**: a plugin that panics or spins forever → invoke returns a mapped `CapabilityError::Internal`, other plugins and native caps unaffected (fuel cap test).
- **Guest asks for secret material or forbidden access**: plugin calls `kv_get` for another app's prefix, or `cap_call` on a capability it doesn't declare in `required_caps` → `permission_denied`.
- **Host fn called outside its context**: `job_checkpoint` when the invoke isn't inside a job → error, not panic.
- **Checkpoint parked on approval**: plugin job gated at a destructive step must survive a host restart — `interrupted` resume behavior identical to native jobs.

---

### Task 1: `remotease-plugin-abi` crate — the wire contract

**Files:**
- Create: `crates/remotease-plugin-abi/Cargo.toml`, `crates/remotease-plugin-abi/src/lib.rs`
- Modify: `Cargo.toml` workspace members
- Test: `crates/remotease-plugin-abi/tests/abi.rs`

**Interfaces:**
- Consumes: `serde_json::Value`, existing `CapabilityFlags`/`CapabilitySchema` shapes (redeclared here — the ABI crate must not depend on `remotease-registry`, because guests compile it for wasm).
- Produces:
  - `pub const ABI_VERSION: u32 = 1`
  - `pub const EXPORT_MANIFEST: &str = "remotease_manifest"`, `EXPORT_INVOKE: &str = "remotease_invoke"`, `EXPORT_ALLOC: &str = "remotease_alloc"`, `EXPORT_DEALLOC: &str = "remotease_dealloc"`
  - `pub const IMPORT_MODULE: &str = "remotease"`
  - `pub struct PluginManifest { pub abi: u32, pub id: String, pub name: String, pub version: String, pub capabilities: Vec<PluginCapabilityDecl>, pub required_caps: Vec<String> }`
  - `pub struct PluginCapabilityDecl { pub name: String, pub flags: FlagsDecl, pub schema: SchemaDecl }` where `FlagsDecl { destructive, human_only, long_running: bool }`, `SchemaDecl { input: Value, output: Value }` — wire-identical to the registry types.
  - `pub struct InvokeRequest { pub capability: String, pub input: Value, pub in_job: bool }`
  - `pub struct HostCallRequest { pub capability: String, pub input: Value }` — payload of `cap_call`.
  - `pub struct HostReply { pub ok: Option<Value>, pub err: Option<HostError> }`, `pub struct HostError { pub code: String, pub message: String }`
  - `pub fn pack(ptr: u32, len: u32) -> u64` / `pub fn unpack(packed: u64) -> (u32, u32)` — the pointer convention every host fn and export uses.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn manifest_round_trips() { /* serialize PluginManifest → Value → deserialize → equal; pack/unpack round-trip for boundary values (0,0) and (u32::MAX,u32::MAX) */ }
#[test]
fn invoke_request_shape_is_stable() { /* to_value(InvokeRequest) == json!({"capability":..., "input":..., "in_job":...}) */ }
```

- [ ] **Step 2: Run test to verify it fails** — `cargo test -p remotease-plugin-abi` → crate doesn't exist.
- [ ] **Step 3: Implement** — pure serde structs; no logic beyond pack/unpack.
- [ ] **Step 4: Run test to verify it passes.**
- [ ] **Step 5: Commit** — `feat(abi): plugin wire contract v1`.

### Task 2: `remotease-plugin-sdk` — guest-side library

**Files:**
- Create: `crates/remotease-plugin-sdk/Cargo.toml`, `src/lib.rs`, `src/ctx.rs`, `src/export.rs`
- Test: `crates/remotease-plugin-sdk/tests/sdk.rs`

**Interfaces:**
- Consumes: `remotease-plugin-abi`.
- Produces:
  - `pub trait PluginCapability` — guest twin of the host trait: `fn decl() -> PluginCapabilityDecl; fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError>`. Implementors must also implement `Default` — `remotease_invoke` dispatch constructs a fresh instance per call. Guest capabilities are synchronous in source: `cap_call`/`job_checkpoint` are plain extern calls from the guest's view — the host side binds them as async functions (wasmtime `async_support`, Task 3) so a checkpoint parked on approval suspends rather than blocking a thread.
  - `pub struct PluginCtx { in_job: bool }` with `pub fn cap_call(&self, cap: &str, input: Value) -> Result<Value, GuestError>`, `pub fn kv_get/kv_set/kv_delete(&self, key: &str, ...)`, `pub fn log(&self, line: &str)`, `pub fn job_checkpoint(&self, step: &str) -> Result<(), GuestError>` (err when `!in_job`), `pub fn job_submit(&self, cap: &str, input: Value, requires_approval: bool) -> Result<i64, GuestError>`.
  - `pub enum GuestError { NotFound, PermissionDenied, InvalidInput, Internal(String) }` — codes mirror `CapabilityError::code()`.
  - `remotease_plugin_sdk::plugin_main!(manifest_value, [MyCap, OtherCap])` — macro emitting the four `#[no_mangle] extern "C"` exports (`remotease_manifest`, `remotease_invoke`, `remotease_alloc`, `remotease_dealloc`), the `extern "C"` host-fn declarations under `#[link(wasm_import_module = "remotease")]`, dispatch table `capability name → impl`, and JSON marshal/unmarshal over `pack`/`unpack`.
  - `remotease_invoke` catches panics (`catch_unwind`) → `HostReply{err: internal}` rather than trapping.

- [ ] **Step 1: Write the failing test** — a native-compilation smoke test: define a dummy cap, build the dispatch table the macro generates, call `remotease_invoke`-equivalent dispatch with a `InvokeRequest`, assert reply shape. (Host-fn externs are stubbed for `#[cfg(not(target_arch = "wasm32"))]` with `unreachable!` so the crate compiles and unit-tests natively; `cap_call` etc. panic if invoked — tests only exercise dispatch.)
- [ ] **Step 2: Run → fail (crate missing).**
- [ ] **Step 3: Implement** — macro, `PluginCtx` wrappers serializing `HostCallRequest` through `remotease_alloc`-style buffers.
- [ ] **Step 4: Run → pass.**
- [ ] **Step 5: Commit** — `feat(sdk): guest-side plugin library`.

### Task 3: `remotease-plugins` host — wasmtime loader + invoke

**Files:**
- Create: `crates/remotease-plugins/Cargo.toml`, `src/host.rs`, `src/guest.rs` (marshal), `src/error.rs`
- Modify: `Cargo.toml` workspace
- Test: `crates/remotease-plugins/tests/host.rs` — needs a real wasm artifact: add `rust-toolchain.toml` target `wasm32-wasip1`, and a tiny `examples/hello-guest/` crate using Task 2's SDK, compiled in the test via `cargo build --target wasm32-wasip1` invoked with `std::process::Command` (skip gracefully with `eprintln!` + early return if the target is absent, but the blueprint will provide it — note this in the test docstring).

**Interfaces:**
- Consumes: `remotease-plugin-abi`, `wasmtime` (features `async`, `fuel`, `cranelift`), `async-trait`, `tokio`.
- Produces:
  - `pub struct PluginHost { /* Engine with fuel enabled + memory cap 256 MiB via StoreLimitsBuilder */ }`
  - `pub struct PluginHandle { pub id: String, pub manifest: PluginManifest }`
  - `impl PluginHost`: `pub fn new() -> Result<Self, PluginError>`; `pub async fn load(&self, wasm_path: &Path) -> Result<PluginHandle, PluginError>` (instantiate, call `remotease_manifest`, validate `abi == ABI_VERSION`, reject duplicate capability names already in its loaded set); `pub async fn invoke(&self, plugin_id: &str, capability: &str, input: Value, ctx: GuestCtx) -> Result<Value, CapabilityError>` where `pub struct GuestCtx { pub services: Arc<dyn GuestServices>, pub in_job: bool }`.
  - `#[async_trait] pub trait GuestServices` — the host-side counterpart of `PluginCtx`: `cap_call(plugin_id, req: HostCallRequest) -> Result<Value, CapabilityError>`; `kv_get/kv_set/kv_delete(plugin_id, key, Option<Value>) -> ...`; `log(plugin_id, line)`; `job_checkpoint(plugin_id, step) -> Result<(), CapabilityError>`; `job_submit(plugin_id, cap, input, requires_approval) -> Result<i64, CapabilityError>`. The linker binds these via `func_wrap_async` and invokes the guest with `call_async` (`Config::async_support(true)`) — never `Handle::block_on`, which deadlocks/panics inside the tokio runtime. Fuel accrues only while guest code executes, so an approval-parked checkpoint doesn't burn fuel.
  - `pub enum PluginError { Load, BadAbi(u32), Manifest(String), Invoke(String) }`.
  - Fuel: `store.set_fuel(100_000_000)` per invoke; fuel exhaustion → `CapabilityError::Internal("plugin exhausted fuel")`. Store created fresh per invoke (no cross-call state leaks). Engine: `Config::async_support(true).consume_fuel(true)` + epoch ticking as a fallback watchdog.

- [ ] **Step 1: Write the failing test**

```rust
#[tokio::test]
async fn hello_guest_registers_and_invokes() {
    // build examples/hello-guest for wasm32-wasip1, load, manifest has
    // capability "hello.greet", invoke({"name":"x"}) == {"greeting":"hello x"}
}
#[tokio::test]
async fn trapping_guest_errors_not_panics() { /* guest that panic!()s → CapabilityError::Internal */ }
#[tokio::test]
async fn fuel_cap_stops_spin() { /* guest with loop {} → internal fuel error in < 10s */ }
#[tokio::test]
async fn manifest_out_of_bounds_ptr_errors() { /* crafted module returning ptr beyond memory → Load/Invoke error */ }
```

- [ ] **Step 2–5:** fail → implement (linker `func_wrap` trampolines calling `GuestServices`; read/write guest memory via `Memory::data`/`data_mut`; wrap every guest call in the panic-safe boundary) → pass → commit `feat(plugins): wasmtime host, memory marshal, fuel cap`.

### Task 4: Bridge `GuestServices` to platform services

**Files:**
- Create: `crates/remotease-plugins/src/services.rs`, `crates/remotease-plugins/src/capability.rs` (`PluginCapability` adapter)
- Modify: `crates/remotease-plugins/src/lib.rs`
- Test: `crates/remotease-plugins/tests/services.rs`

**Interfaces:**
- Consumes: `Registry::invoke(Actor, &str, Value)` (audit included), `Inventory::kv(app_id)` → `AppKv::{get,set,delete}`, `JobsHandle` for `job_submit` (creates `PluginJobHandler` in Task 6), Task 3 `GuestServices`.
- Produces:
  - `pub struct PlatformServices { registry: Registry, inventory: Inventory, /* jobs wired in Task 6 */ }` implementing `GuestServices`: `cap_call` validates `req.capability ∈ manifest.required_caps` for that plugin (else `PermissionDenied`), then `registry.invoke(caller_actor, ...)`; kv scoped to `inventory.kv(&format!("plugin:{plugin_id}"))`; `log` → `tracing::info!(plugin = id, ...)` plus job log when `in_job`.
  - `pub struct PluginCapability { plugin_id: String, decl: PluginCapabilityDecl, host: Arc<PluginHost> }` implementing `remotease_registry::Capability` — `name()`/`flags()`/`schema()` straight from decl; `call(ctx, input)` → `host.invoke(plugin_id, name, input, GuestCtx { services: platform_services.clone(), in_job: ctx.jobs_in_context })`. Caller's `ctx.actor` is captured into the per-invocation state so nested `cap_call`s keep the real actor.
  - How `PluginCapability::call` learns it is inside a job: registry dispatch gives it `CallCtx` which does NOT carry the `JobRun`. Add `pub in_job: Option<Arc<dyn JobRun>>` field to `CallCtx` (default `None`); `remotease-jobs` sets it when invoking a capability as a job handler — see Task 6 for the handler side. Additive field, no behavior change for existing caps.

- [ ] **Step 1: Write the failing test** — services tests using stub `GuestServices` assertions: cap_call for undeclared cap → PermissionDenied; kv keys isolated per plugin id (`plugin:a` can't read `plugin:b`'s row — test via two ids); a plugin-provided capability invoked through `Registry::invoke` produces an audit row with the *caller's* actor (`agent:test`), not the plugin id.
- [ ] **Step 2–5:** fail → implement → pass → commit `feat(plugins): GuestServices→platform bridge, PluginCapability adapter`.

### Task 5: Platform primitive capabilities (`ssh.*`, `secrets.*`, `inventory.vps.*`)

**Files:**
- Create: `crates/remotease-platform-caps/` (new crate so apps/plugins share names) with `src/ssh.rs`, `src/secrets.rs`, `src/inventory.rs`, `src/managed_file.rs`
- Modify: `Cargo.toml`, `crates/remotease-core/src/main.rs` (register them)
- Test: `crates/remotease-platform-caps/tests/primitives.rs`

**Interfaces:**
- Consumes: `CallCtx`, `SshPool::new(Arc::clone(&ctx.secrets), ctx.inventory.clone())` (per-invocation pattern from `import.rs:228`), `SecretStore::{put,…}`, `Inventory::{get_vps,add_vps,set_status,set_credentials,set_host_key}`.
- Produces (all plain `Capability`s, registered at boot — native callers can use them too, which is what makes the plugin boundary honest):
  - `ssh.exec {vps_id, cmd} → {exit_code, stdout, stderr}` — wraps `SshPool::exec`.
  - `ssh.probe {vps_id} → {reachable, host_key_fp?, uname?}` — wraps `SshPool::verify_probe`.
  - `secrets.put {kind: "password"|"key", value} → {ref}` — input value never logged; audit sees hash only.
  - `secrets.new_key {label} → {ref, public_key}` — generate ed25519, store private, return ref + pubkey (this is what `harden` needs before writing authorized_keys).
  - `inventory.vps.get {id} → vps_json`, `inventory.vps.add {…NewVps fields} → vps_json`, `inventory.vps.set_status {id, status}`, `inventory.vps.set_credentials {id, ssh_user, key_ref?|password_ref?}`, `inventory.vps.set_host_key {id, fp}` — `vps_json` is the `pub(crate)` serializer already in `app-vps` (move it into this crate or duplicate the shape — plan chooses **move** to `remotease-platform-caps`, app-vps imports it).
  - `sys.managed_file.write {path, content_b64, mode} → {path}` — `path` must normalize under one of the allowlisted roots `~/.remotease/` or `~/.ssh/`; rejects `..`, absolute paths, other roots; writes with `mode` (umask-safe, `#[cfg(unix)] PermissionsExt`, non-unix `File::create` + note). This covers `vps.profile.write`'s ssh_config fragment and key materialization (`content` supplied by caller — the caller got it via a `secrets.read_bytes_for_file`? NO — simpler: `sys.keyfile.write {secret_ref, name} → {path}` resolving the ref host-side and writing `~/.remotease/keys/<name>` mode 0600; key material never enters the guest).
- Flags: `ssh.exec`/`ssh.probe`/`inventory.vps.*` default flags; `secrets.put`/`secrets.new_key`/`sys.keyfile.write`/`sys.managed_file.write` default flags too — the *callers'* gating (job approval) covers them; do not mark `human_only` (agent must drive hardening).

- [ ] **Step 1: Write the failing tests** — `ssh.exec` against the existing `testserver.rs` harness (pattern from app-vps tests); `secrets.put` returns ref whose material round-trips only via resolver-feature crates; `sys.managed_file.write` rejects `/etc/passwd`, `../x`, `/abs` and accepts `keys/k1` under `~/.remotease`.
- [ ] **Step 2–5:** fail → implement → pass → commit `feat(caps): platform primitive capabilities for plugin consumption`.

### Task 6: Jobs across the plugin boundary

**Files:**
- Modify: `crates/remotease-registry/src/capability.rs` (CallCtx `in_job` field — Task 4 introduced it; this task wires the producer), `crates/remotease-jobs/src/runner.rs`, `crates/remotease-plugins/src/services.rs` (`job_submit`, `job_checkpoint`, `job_log` impls)
- Create: `crates/remotease-plugins/src/job.rs` (`PluginJobHandler`)
- Test: `crates/remotease-plugins/tests/jobs.rs`

**Interfaces:**
- Consumes: `JobsHandle::submit(handler, meta)`, `JobRun::{checkpoint,log}`, Task 3 `invoke`.
- Produces:
  - `pub struct PluginJobHandler { host: Arc<PluginHost>, plugin_id: String, capability: String, input: Value, destructive_steps_fn: ??? }` — `destructive_steps` must come from the guest: extend manifest decl with `pub gated_steps: Option<Vec<String>>` in `PluginCapabilityDecl` (ABI already versioned; additive `#[serde(default)]`). `PluginJobHandler::destructive_steps()` returns them; `run(ctx, job)` calls `host.invoke(..., GuestCtx{ services, in_job: true })` while stashing `job` (`Arc<dyn JobRun>`) in the invocation's `GuestCtx` so the `job_checkpoint`/`job_log` host fns route to it.
  - `job_submit` (host fn): builds `PluginJobHandler` + `JobMeta { capability: format!("{}.{}", plugin_id … — NO: capability name is already the full name from the manifest (`vps.harden`); meta.capability = that name`, input_hash = sha256 of canonical input, actor = caller actor, requires_approval }` → `ctx.jobs.submit`. Guest receives job id.
  - `job_checkpoint` outside a job ctx → `CapabilityError::Internal("not in a job")`.

- [ ] **Step 1: Write the failing test** — guest cap `test.slow` flagged `long_running`+`destructive` with `gated_steps: ["gate"]`; invoke via `job_submit` → job reaches `awaiting` at `gate`; `approve` → resumes inside the same wasm invoke → `done`; guest log lines appear on the job log; `job_checkpoint` on a non-job invoke errors. Include the Review-Focus restart case: drop all handles mid-`awaiting`, `resume_pending` → `interrupted`, re-invoke.
- [ ] **Step 2–5:** fail → implement → pass → commit `feat(plugins): durable jobs across the ABI`.

### Task 7: Core wiring — load, list, CLI

**Files:**
- Modify: `crates/remotease-core/src/main.rs`, `crates/remotease-web/src/lib.rs`, `crates/remotease-web/src/routes.rs`
- Create: `crates/remotease-core/src/plugins.rs` (scan dir + register), `crates/remotease-web/src/routes/plugins.rs` if routes.rs is already split that way — check and follow the existing file pattern.
- Test: `crates/remotease-core/tests/plugins_boot.rs`

**Interfaces:**
- Produces:
  - Boot: after `register()` calls in `main`, scan `<data_dir>/plugins/*.wasm` (create dir if missing); each → `PluginHost::load` → for each `manifest.capabilities` → `registry.register(PluginCapability)`. A plugin that fails to load logs `tracing::error!` and does NOT abort boot (Review Focus: malformed wasm).
  - `GET /api/plugins` → `[{id, name, version, capabilities: [names]}]`.
  - CLI: `remotease plugins list` (prints the same), `remotease plugins install <path.wasm>` (copies into the dir + validates by loading).

- [ ] **Step 1: Write the failing test** — fixture wasm in a temp data_dir, boot the router (pattern from `tests/mcp_bridge.rs`), `GET /api/plugins` shows it, `POST /api/cap/hello.greet` works, `GET /api/capabilities` lists it, audit row exists.
- [ ] **Step 2–5:** fail → implement → pass → commit `feat(core): plugin loading, /api/plugins, CLI`.

### Task 8: Migrate `remotease-app-vps` onto the SDK — interface unchanged

**Files:**
- Modify: `crates/apps/remotease-app-vps/` — restructure `ctx` use behind a small `Services` facade the crate defines (`trait Svc { async fn ssh_exec… }` is too heavy; the simpler call: each capability's `call(ctx: &CallCtx,…)` body already isolates platform access at a few sites — replace `SshPool::new(...)` with `ctx.registry.invoke(actor,"ssh.exec",…)` equivalents and `ctx.inventory.*`/`ctx.secrets.*` calls with the Task-5 capability invokes). `vps_json` import flips to `remotease_platform_caps`.
- Create: `crates/apps/remotease-app-vps/src/bin/vps_plugin.rs` — `plugin_main!` exporting the same capability names/schemas/flags via the SDK, with the `Capability` impls sharing the pure-logic core (recipe render, input validation, vps_json shape) through `#[cfg]`-free shared modules where possible.
- Test: `crates/apps/remotease-app-vps/tests/wasm_golden.rs` — compile the plugin bin for wasm32-wasip1 (same Command-build pattern as Task 3), load it, run the **same fake-vps golden path** the e2e test uses: `vps.import` → `vps.harden` (job, approve at lockout gate) → `vps.profile.write` — proving identical external behavior.

**Interfaces:**
- Consumes: everything above.
- Produces: the same registered capability names — `vps.list`, `vps.import`, `vps.probe`, `vps.harden`, `vps.profile.write` — now backed by a wasm plugin. Native registration stays the **default** (`remotease_app_vps::register`) until the wasm artifact ships in releases; a config/env switch `REMOTEASE_VPS_AS_PLUGIN=1` swaps registration for plugin loading in `main` — the point of M2 is the *interface* is unchanged, not that the binary links differently today.

- [ ] **Step 1: Write the failing test** — the wasm golden-path test (it fails while `vps.import` in wasm still reaches for `SshPool`).
- [ ] **Step 2–5:** implement the capability-by-capability rerouting (import → probe_box via `ssh.probe`/`ssh.exec` caps; secrets via `secrets.put`/`secrets.new_key`; inventory writes via `inventory.vps.*`; harden job via `job_submit` + `job_checkpoint`; profile via `sys.managed_file.write`/`sys.keyfile.write`) → test passes → commit `feat(vps): run the app through the plugin ABI`.

### Task 9: Sandbox hardening + hostile-plugin tests

**Files:**
- Modify: `crates/remotease-plugins/src/host.rs`
- Test: `crates/remotease-plugins/tests/sandbox.rs`

- [ ] **Step 1: Write the failing tests**
  - guest `std::fs::read("/etc/passwd")` → error (`WasiCtx` built with no preopens).
  - guest attempts `sock_connect`/`std::net` → error (no such imports — denylist is structural).
  - guest requests 1 GiB allocation → memory-cap error.
  - guest loops forever → fuel error (already covered in Task 3; keep as regression).
  - `cap_call` to a capability not in `required_caps` → permission_denied (Task 4 covers; keep as regression).
  - guest sends huge string to `log` → truncated at 4 KiB, not stored raw.
- [ ] **Step 2–5:** implement (minimal `WasiCtx` — stdout/stderr inherited only for `remotease` logging? NO: deny stdout entirely, guests use the `log` host fn; no preopens; `StoreLimits` memory cap) → pass → commit `feat(plugins): sandbox hardening`.

### Task 10: Cross-OS build parity + CI matrix

**Files:**
- Modify: `docs/ci.yml` (matrix `os: [ubuntu-latest, windows-latest, macos-latest]` for the rust job), `crates/remotease-shell/src/pty.rs` + `remotease-core` cfg sites if `cfg(unix)` assumptions break Windows `cargo check` (file modes, `PermissionsExt`, PTY `which` paths).
- Test: run `cargo check --workspace` and fix what surfaces; on this Linux box also `cargo check --target x86_64-pc-windows-msvc` is NOT available — instead gate POSIX-only code with `#[cfg(unix)]`/`#[cfg(windows)]` and rely on the CI matrix to validate (the workflow file is docs/ci.yml until the user moves it — keep updating that file).

- [ ] **Step 1:** run `cargo check --workspace` and `grep -rn "cfg(unix)\|PermissionsExt\|0o6" crates/` — list every POSIX assumption; write fixes.
- [ ] **Step 2:** implement cfg-gates (e.g. `set_permissions(0600)` behind `#[cfg(unix)]`, shell-path resolution for Windows `cmd`/`pwsh` fallback).
- [ ] **Step 3:** fmt/clippy/test green; commit `feat(build): cross-OS parity, ci matrix`.

### Task 11: Plugin authoring docs + SDK example polish

**Files:**
- Create: `docs/plugins.md` (manifest format, ABI version, host-fns table, `plugin_main!` usage, sandbox limits, install via `remotease plugins install`), `examples/` README pointer.
- Modify: `README.md` (plugin section).

- [ ] **Step 1:** write `docs/plugins.md` from the ABI/SDK code (exact export/import names from Task 1 constants, not paraphrased).
- [ ] **Step 2:** verify by walking the hello-guest example end-to-end (`cargo build --target wasm32-wasip1`, `remotease plugins install`, curl the cap).
- [ ] **Step 3:** commit `docs: plugin authoring guide`.

---

## Self-review notes

- **Spec coverage:** §2 tenants→Tasks 4/5; §12 M2 (wasmtime host+SDK, vps migration unchanged, win/mac builds)→Tasks 1–10. Marketplace/devbox apps remain M3+.
- **Type consistency:** `PluginManifest`, `HostCallRequest`, `GuestServices`, `PluginCapability`, `PluginJobHandler`, `CallCtx.in_job` are the cross-task names; implementers must not rename them.
- **Execution:** same workflow as M1 — fresh implementer+reviewer per task, ≤2 fix rounds, adjudication ledger at `.superpowers/sdd/2026-10-02-remotease-m2/progress.md`, whole-branch review at the end.

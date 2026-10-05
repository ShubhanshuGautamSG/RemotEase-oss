# Remotease M4 — Remote-Dev App Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A `dev` app that turns any managed VPS into a one-click remote dev environment — `dev.setup` installs code-server on the box as a durable job, `dev.open` returns a working `http://127.0.0.1:<port>` URL via a managed SSH local forward, `dev.remote_ssh` emits a `vscode://` deep link for users who prefer native VS Code Remote-SSH, and `dev.uninstall` tears it all down behind an approval gate. Ships native in-tree **and** as a `dev_plugin` wasm guest twin, same shape as `vps`/`marketplace`.

**Architecture:** three layers, matching the established pattern.

- **Platform primitives** in `remotease-platform-caps`:
  - `ssh.forward` / `ssh.forward_stop` — a generic managed local port-forward (`127.0.0.1:L → box:R`) backed by a new `ForwardManager` that resolves the vps row's `key_ref`, materializes the key via the same managed-keyfile path as `sys.keyfile.write`, and spawns the host's `ssh -N -L`. Generic (not dev-specific) so M5 and future apps reuse it.
  - `inventory.dev.get/set/remove` — the dev app's install records in `app_kv` under the hardcoded scope `dev` (key `vps:<vps_id>` → JSON record). No migration: `app_kv` already exists. Dedicated caps (not generic `kv.*`) keep per-app isolation — a plugin granted `inventory.dev.*` cannot read `plugin:*` or another app's scope.
- **`remotease-app-dev`** (in-tree app): shared `core` (pure — release spec, install-script and unit-file text generation, status parsing, input validation), native caps `dev.setup`, `dev.status`, `dev.open`, `dev.close`, `dev.remote_ssh`, `dev.uninstall`, and `src/bin/dev_plugin.rs` guest twin. `REMOTEASE_DEV_AS_PLUGIN=1` swaps native registration for the wasm plugin — same pattern as `REMOTEASE_VPS_AS_PLUGIN`/`REMOTEASE_MARKET_AS_PLUGIN`.
- **UI:** a Dev page listing managed boxes with their dev status; Setup (job), Open IDE (URL), Remote-SSH link, Uninstall (approval-gated job).

**Security model:** code-server binds `127.0.0.1:8080` on the box with `--auth none` — it is reachable *only* through the SSH local forward, which itself requires the managed deploy key. No public listener, no second credential, no password to manage. The forward runs via the user's own `ssh` binary so it works identically on Windows (OpenSSH ships inbox)/macOS/Linux; `StrictHostKeyChecking=accept-new` + `ExitOnForwardFailure=yes`.

**Setup recipe** (runs over `ssh.exec` as the box's `ssh_user`): download the pinned code-server tarball from GitHub releases *on the VPS* (`curl -fsSL`/`wget -q`, arch-mapped `amd64|arm64`), extract to `~/.local/lib/code-server-<ver>`, symlink `~/.local/bin/code-server`, then start it under a **system** systemd unit `/etc/systemd/system/remotease-code-server.service` with `User=<ssh_user>` (root works directly; `deploy`/non-root uses `sudo -n`; `systemctl --user` is deliberately avoided — it fails over SSH without a lingering logind session). Boxes without systemd or without sudo fall back to a `nohup`+pidfile supervisor. Verify = process alive (`pgrep -f code-server`); a `curl -sf http://127.0.0.1:8080/healthz` probe is best-effort (fresh boxes may still be booting the service — a soft miss logs but doesn't fail the job, the row lands `status: "installed"`).

**Tech Stack:** existing workspace + tokio (`Command` for the forward child), serde_json, sqlx (via `AppKv`), rust-embed for nothing new. UI: React Dev page + vitest.

**Spec:** `docs/superpowers/specs/2026-10-01-remotease-design.md` (§12 milestone M4)

## Global Constraints

- Localhost-only API + bearer token; **no secret material in logs/audit/API** — `ssh.forward` never returns key material, only the managed keyfile *path* inside the spawn command (and the path is under the platform's managed dir, not the reply). The forward's local URL is loopback-only.
- `Actor::{Human,Agent}` only; plugin caps carry the caller's actor.
- `dev.uninstall` removes software and state: `flags.destructive = true` and runs as a durable job with `uninstall` in `gated_steps` — same approval-gate pattern as `market.destroy`. `dev.setup` is a durable job but **not** gated (installing software the user explicitly requested spends nothing and destroys nothing).
- No new ambient authority for plugins: `dev_plugin`'s `required_caps` is exactly what it calls (`ssh.exec`, `ssh.probe`, `ssh.forward`, `ssh.forward_status`, `ssh.forward_stop`, `inventory.vps.get`, `inventory.vps.list`, `inventory.dev.get`, `inventory.dev.set`, `inventory.dev.remove`, `vps.profile.write`).
- `ssh.forward` must not leak key material to logs; spawned `ssh` stderr goes to the forward's log handle, never to secrets. The managed keyfile is 0600 under the platform managed dir (reuse the `sys.keyfile.write` materialization path — do not write a second one).
- The install script is generated by `core` as pure text (unit-tested) — never string-interpolate unvalidated input into remote shell; `name`/`workspace` inputs are validated to safe charset before they reach a command.
- Forward children are bounded: `ForwardManager` enforces `MAX_FORWARDS = 64` and one forward per `(vps_id, remote_port)` — re-open reuses or respawns a dead child, never stacks.
- `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` stay green after every task.
- Never create/modify `.github/workflows/` — CI lives at `docs/ci.yml`.

## Review Focus

- **Keyfile hygiene**: `ssh.forward` materializes `ssh_key:*` refs only, 0600, under the managed dir — same guarantees as `sys.keyfile.write`. No other secret kind may reach a file.
- **Command injection**: every value reaching the spawned `ssh` argv is a discrete arg (never a shell string); every value in the remote install script is either generated by `core` or validated (`workspace` path charset, `release_url` must be https+tar.gz).
- **Approval honesty**: `dev.uninstall` parks at `uninstall` before any remote rm; a direct `inventory.dev.remove` outside the job does not stop the remote service — review whether the state row can drift from reality.
- **wasm parity**: `dev_plugin` runs setup/open/uninstall entirely via `cap_call`; the guest never touches the host filesystem or spawns processes itself — `ssh.forward` is the host-side primitive doing the spawn.
- **Job scope**: `dev.open`'s forward spawn is safe outside a job (a loopback tunnel is not destructive) — no job-scope requirement; document why it differs from `provider.create`.
- **Fallback honesty**: nohup path is exercised by the docker e2e (no systemd in the test container); systemd path is covered by generated-text unit tests, not executed.

---

### Task 1: platform-caps — `inventory.dev.*` kv-backed install records

**Files:**
- Modify: `crates/remotease-platform-caps/src/inventory.rs`, `crates/remotease-platform-caps/src/lib.rs` (register)
- Test: `crates/remotease-platform-caps/tests/primitives.rs` (extend)

**Interfaces:**
- `DevInstall { vps_id: i64, flavor: String /* "code-server" */, version: String, remote_port: u16, workspace: Option<String>, status: String /* "installed" | "failed" */, installed_at: String }` — serialized whole-record into `app_kv` scope `dev`, key `vps:<vps_id>`.
- `inventory.dev.get{vps_id} → {install: DevInstall|null}`; `inventory.dev.set{install: DevInstall} → {install}`; `inventory.dev.remove{vps_id} → {removed: bool}`; `inventory.dev.list{} → {installs: [DevInstall]}`.
- Storage: `ctx.inventory.kv("dev")` — keys `vps:<id>`; `list` iterates the scope's keys (add `AppKv::list()` if missing — check `crates/remotease-inventory/src/kv.rs` first; if adding it, migration-free: `SELECT key FROM app_kv WHERE app_id = ?`).

- [ ] **Step 1:** failing tests — set→get→list→remove round-trip; malformed vps_id rejected; remove of absent key is `removed:false` not an error; scope isolation (a `plugin:x` kv row never appears in `inventory.dev.list`).
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(platform-caps): inventory.dev.* install-record caps`.

### Task 2: platform-caps — `ForwardManager` + `ssh.forward`/`ssh.forward_stop`

**Files:**
- Create: `crates/remotease-platform-caps/src/forward.rs`
- Modify: `crates/remotease-platform-caps/src/lib.rs` (constructor plumbing), `crates/remotease-platform-caps/src/managed_file.rs` (export the keyfile-materialize helper if not already reusable)
- Test: `crates/remotease-platform-caps/tests/forward.rs`

**Interfaces:**
- `pub trait ForwardSpawner: Send + Sync` — `fn spawn(&self, spec: &ForwardSpec) -> io::Result<Box<dyn ForwardChild>>`; `ForwardChild { fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>; fn kill(&mut self) -> io::Result<()> }`. `SystemForwardSpawner` runs `tokio::process::Command`; tests inject a scripted fake. `capabilities_with_home` gains a spawner-override entry point (`capabilities_with(home, spawner)`) so e2e rigs can inject the fake without touching prod wiring.
- `ForwardManager { map: DashMap<(i64, u16), ForwardHandle> }` — `open(spec) -> {local_port}` (allocate `127.0.0.1:0` via `TcpListener`, drop, spawn; on `try_wait == Some(_)` respawn once on next open), `stop(vps_id, remote_port)`, `stop_all()` (called from `open_platform` shutdown — check how other services drain; if no shutdown hook exists, add `ForwardManager::stop_all` to `main.rs` graceful shutdown), `list()`.
- `ForwardSpec { keyfile: PathBuf, user: String, host: String, port: u16, local_port: u16, remote_port: u16 }` → argv: `ssh -i <keyfile> -o StrictHostKeyChecking=accept-new -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 -N -L 127.0.0.1:<L>:127.0.0.1:<R> -p <port> <user>@<host>` — every field a discrete argv arg; `Stdio::null()` for stdin/out, stderr piped to a `tracing` log drainer task.
- `ssh.forward{vps_id, remote_port, local_port?} → {local_port, url}`: resolve vps row (NotFound if absent), require `key_ref` (InvalidInput "box has no key credential" if only password), materialize keyfile via the managed-file path, then `manager.open`. `ssh.forward_stop{vps_id, remote_port?} → {stopped: n}` (absent remote_port stops all forwards for that box). `flags`: neither destructive nor long_running — a loopback tunnel is not destructive; document this in the cap schema description.
- `MAX_FORWARDS = 64` → PermissionDenied "forward limit" when exceeded.

- [ ] **Step 1:** failing tests — fake-spawner: forward records argv exactly (keyfile path, `-L` spec, user@host), idempotent re-open returns same local_port while child alive, dead child respawns once, stop kills, `MAX_FORWARDS` refuses, unknown vps → NotFound, password-only box → InvalidInput, keyfile lands 0600 under managed dir (assert `key_ref` materialization happened; raw key never in reply/logs).
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(platform-caps): managed ssh local forwards`.

### Task 3: `remotease-app-dev` crate skeleton + `core`

**Files:**
- Create: `crates/apps/remotease-app-dev/Cargo.toml`, `src/lib.rs`, `src/core.rs`
- Modify: workspace `Cargo.toml` members
- Test: `crates/apps/remotease-app-dev/tests/core.rs` (pure)

**Interfaces:**
- `pub const CODE_SERVER_VERSION: &str` — pinned release ≥7 days old at implementation time (e.g. `4.1xx.y`); `pub const REMOTE_PORT: u16 = 8080`; `pub const UNINSTALL_STEP: &str = "uninstall"`.
- `pub struct ReleaseSpec { version, arch }` — `release_url(&ReleaseSpec) -> String` (`https://github.com/coder/code-server/releases/download/v{v}/code-server-{v}-linux-{amd64|arm64}.tar.gz`); `detect_arch(uname_m: &str) -> Result<"amd64"|"arm64", CoreError>` (x86_64→amd64, aarch64→arm64, else InvalidInput).
- `install_script(release_url, remote_port) -> String` — the full remote script as generated text: `set -euo pipefail`; mkdir `~/.local/{lib,bin,share/remotease-dev}`; download (`curl -fsSL || wget -qO-`), extract to `~/.local/lib/code-server-<ver>`, symlink `~/.local/bin/code-server`; then service start — systemd path writes `unit_file(user, remote_port)` to `/etc/systemd/system/remotease-code-server.service` via `$SUDO tee` + `daemon-reload` + `enable --now`; nohup fallback writes a run script + `nohup … & echo $! > pidfile`. `SUDO=""` when `id -u = 0`, else `sudo -n`; if neither root nor `sudo -n true` works → nohup path.
- `unit_file(user, remote_port) -> String` — `[Service] User=<u> ExecStart=<home-independent path via %h or the resolved $HOME> code-server --bind-addr 127.0.0.1:<port> --auth none`, `Restart=on-failure`, `[Install] WantedBy=multi-user.target`. Unit content is pure text — unit-tested byte-exact for a known user/port.
- `uninstall_script(remote_port) -> String` — stop/disable unit if present (best-effort), kill pidfile pid (best-effort), rm `~/.local/lib/code-server-*` + symlink + unit + run dir — all guarded, always exits 0 after logging what it removed.
- `verify_cmd(remote_port) -> String` — `pgrep -f 'code-server.*<port>'` (+ soft `curl -sf localhost:<port>/healthz` logged separately).
- `status_parse(pgrep_out, curl_ok) -> {running: bool, listening: bool}`.
- Input parsers `setup_input`, `open_input`, `uninstall_input` + `CoreError` enum — same shape as marketplace `core`.
- `schema::{setup,status,open,close,remote_ssh,uninstall}() -> (Value, Value)` — wire schemas shared by native caps and guest decls. `dev.setup` input: `{vps_id, workspace?, release_url?}` — `release_url` is an `(advanced)` override documented as test/diagnostic; must be `https:` and end `.tar.gz`, else InvalidInput.

- [ ] **Step 1:** failing tests — `detect_arch` mapping+rejections, `install_script`/`unit_file` golden text (assert `User=deploy`, `--auth none`, `127.0.0.1:8080`, no caller string reaches a command unvalidated), `release_url` validation, `status_parse` truth table.
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(dev): core + release/install text`.

### Task 4: `dev.setup` — durable install job

**Files:**
- Create: `crates/apps/remotease-app-dev/src/setup.rs`
- Modify: `crates/apps/remotease-app-dev/src/lib.rs` (`capabilities()` + `register`)
- Test: `crates/apps/remotease-app-dev/tests/setup.rs`

**Interfaces:**
- `dev.setup{vps_id, workspace?, release_url?} → {job_id}` — `flags {long_running: true}`; durable `SetupJob`. Body: `inventory.vps.get` (NotFound fast) → `ssh.probe` (NotFound/Unreachable → InvalidInput "box unreachable — provision/import first") → `ssh.exec` `uname -m` → `detect_arch` → `ssh.exec` `install_script` (single heredoc'd `bash -s` invocation — script passed via stdin-safe encoding: `base64 -d | bash` pattern; check how `harden` recipe transports multi-line commands and reuse it) → `ssh.exec` `verify_cmd` → `inventory.dev.set{flavor:"code-server", version, remote_port:8080, status:"installed"}`. Any step failure → `inventory.dev.set{status:"failed"}` then propagate — the row records the attempt.
- The job is **not** approval-gated (no spend, no destroy); `destructive: false`, `long_running: true`.

- [ ] **Step 1:** failing tests — scripted `ssh.exec` replies drive the whole job via a fake-cap harness (same seam the marketplace tests use — check `remotease-app-marketplace/tests/` for the `invoke`/`harness` rig shape and reuse its pattern): unknown vps → not_found before any ssh.exec; unreachable → invalid_input; install-script failure → failed row + job error; success → `installed` row with version+port; `release_url` override reaches the script, non-https override rejected.
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(dev): dev.setup install job`.

### Task 5: `dev.status`, `dev.open`, `dev.close`, `dev.remote_ssh`

**Files:**
- Create: `crates/apps/remotease-app-dev/src/status.rs`, `src/open.rs`
- Test: `crates/apps/remotease-app-dev/tests/open.rs`

**Interfaces:**
- `dev.status{vps_id} → {install, running, listening, forward: {local_port, url}|null}` — `inventory.dev.get` + `ssh.exec` `verify_cmd` (best-effort: probe failure → `running:false`, not an error) + forward lookup via `ssh.forward_status{vps_id, remote_port}` → `{forward}` — implemented as `ForwardManager::get`, the zero-side-effect read (`ssh.forward` would rewrite the keyfile and spawn a tunnel for a status lookup).
- `dev.open{vps_id, workspace?} → {url, local_port}` — requires `install.status == "installed"` else InvalidInput "run dev.setup first"; calls `ssh.forward{vps_id, remote_port:8080}`; `url = http://127.0.0.1:<L>/` + `?folder=<workspace>` when given (URL-encoded).
- `dev.close{vps_id} → {stopped}` → `ssh.forward_stop{vps_id, remote_port:8080}`.
- `dev.remote_ssh{vps_id, workspace?} → {alias, url}` — `vps.profile.write` (idempotent), `alias = remotease-<vps name>`, `url = vscode://vscode-remote/ssh-remote+<alias>` + `/<workspace>` when given. Read-only, no flags.

- [ ] **Step 1:** failing tests — open-without-install → invalid_input; open returns the forward's local_port in the URL; workspace lands URL-encoded as `?folder=`; remote_ssh emits the profile-write call + correct deep link; close maps to forward_stop.
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(dev): status/open/close/remote_ssh`.

### Task 6: `dev.uninstall` — gated teardown job

**Files:**
- Create: `crates/apps/remotease-app-dev/src/uninstall.rs`
- Test: `crates/apps/remotease-app-dev/tests/uninstall.rs`

**Interfaces:**
- `dev.uninstall{vps_id} → {job_id}` — `flags {destructive: true, long_running: true}`; `UninstallJob` with `destructive_steps() = ["uninstall"]`. Body: `job.log` what's about to be removed → `job.checkpoint(UNINSTALL_STEP)` → `ssh.exec` `uninstall_script` → `ssh.forward_stop{vps_id}` best-effort → `inventory.dev.remove` → `{removed: true}`.
- Checkpoint-park must happen **before** any remote rm — mirrors `market.destroy`.

- [ ] **Step 1:** failing tests — job parks at `uninstall` before any ssh.exec runs (assert zero exec calls pre-approval); approval → script runs → row removed → forward stopped; script failure still removes nothing remote-side and leaves the row.
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(dev): gated uninstall job`.

### Task 7: wasm twin — `dev_plugin` + `REMOTEASE_DEV_AS_PLUGIN`

**Files:**
- Create: `crates/apps/remotease-app-dev/src/bin/dev_plugin.rs`
- Modify: `crates/apps/remotease-app-dev/Cargo.toml` (`plugin-sdk` dep, cfg gates), `crates/remotease-core/src/main.rs` (`REMOTEASE_DEV_AS_PLUGIN` swap + missing-plugin guard, mirroring the vps/marketplace blocks at both registration sites), `crates/remotease-core/src/plugins.rs` reserved-name plumbing if needed
- Test: `crates/apps/remotease-app-dev/tests/wasm_dev.rs` (same rig as `wasm_market.rs`)

**Interfaces:**
- `PluginCapability` impls `Setup`/`Status`/`Open`/`Close`/`RemoteSsh`/`Uninstall` built from `core` + `cap_call`; `plugin_main!(manifest(), [...])`. `dev.setup`/`dev.uninstall` use the established non-job-invoke → `ctx.job_submit(name, input, true)` → re-invoked-in-job → `ctx.job_checkpoint` + `cap_call` orchestration (`market_plugin.rs` is the template).
- Manifest: `id "dev"`, `required_caps` = exactly the called set (see Global Constraints); `dev.uninstall` decl carries `gated_steps: ["uninstall"]`.
- `dev.open` inside a job is legal (it's a plain cap, not a job handler) — the guest in-job `cap_call` path already threads `ctx.job`.

- [ ] **Step 1:** failing tests — manifest parity (names/schemas/flags/gated_steps equal `capabilities()`), required_caps exactly the called set, guest `dev.setup`→job→checkpoint path with fake-cap harness, `dev.open` url through `cap_call`.
- [ ] **Step 2–5:** fail → impl → pass → `cargo build --bin dev_plugin --target wasm32-wasip1` must succeed → commit `feat(dev): wasm twin`.

### Task 8: UI — Dev page

**Files:**
- Create: `ui/src/pages/Dev.tsx`, `ui/src/pages/Dev.test.tsx`
- Modify: `ui/src/api.ts` (`devSetup`, `devStatus`, `devOpen`, `devClose`, `devRemoteSsh`, `devUninstall`, `devInstalls` via `inventory.dev.list`), `ui/src/App.tsx` (route + nav), `ui/src/styles.css` as needed

**Interfaces:** page lists every inventory vps row (via existing `api.vpsList` — check its name) joined with `inventory.dev.list` installs: status chip (`not set up`/`installed`/`failed`), buttons per box — **Set up dev env** (job → existing Jobs page approval pattern), **Open IDE** (dev.open → `window.open(url)`), **VS Code link** (dev.remote_ssh → copyable `vscode://` url), **Close tunnel**, **Uninstall** (job). Job results surface in the existing Jobs view — reuse `onOpenJob` wiring from `Marketplace.tsx`.

- [ ] **Step 1:** failing vitest — renders not-set-up state; setup click posts `dev.setup`; open posts `dev.open` and opens returned url; unlink/edge cases covered like Marketplace tests.
- [ ] **Step 2–5:** fail → impl → pass → commit `feat(ui): dev page`.

### Task 9: e2e — `dev_e2e.rs` against the docker sshd

**Files:**
- Create: `crates/remotease-core/tests/dev_e2e.rs`
- Modify: `crates/remotease-core/tests/marketplace_e2e.rs` rig extraction only if a shared harness pays off — otherwise duplicate the minimal rig (preference: small shared helper if it doesn't restructure the existing test)

**Interfaces:**
- Reuse the M1 docker-sshd rig shape: real `remotease serve`-equivalent registry, real `ssh.exec` against the container, `ssh.forward` constructed with a **scripted `ForwardSpawner`** (the `capabilities_with(home, spawner)` seam from Task 2) so no real tunnel is required; a fixture tarball (`tests/fixtures/fake-code-server.tar.gz`) containing a stub `code-server` script that `sleep infinity`s (generated by the build script or committed as a small tar) served to the recipe via `dev.setup`'s `release_url` override pointing at a `file://`… — if `file://` fails the https validation, the override accepts a `release_url` escape hatch gated to test rigs OR the fixture is served by a tiny `axum`/`http` stub inside the test (pick the least special-cased; document which).
- Assert the golden path: `dev.setup` job → `installed` row → `dev.status` shows `running` (pgrep finds the stub — fake the healthz curl softly) → `dev.open` returns `http://127.0.0.1:<port>` + scripted spawner recorded correct argv → `dev.uninstall` parks at `uninstall` → approve → row gone, remote files removed (`ssh.exec` `test ! -d` check), spawn-kill recorded.
- If no docker daemon is present, the e2e falls back to the scripted in-process russh `TestServer` — the same convention the M1 e2e actually uses (it falls back rather than skipping), so coverage holds on dockerless hosts.

- [ ] **Step 1:** failing test written.
- [ ] **Step 2–5:** pass → commit `test(dev): e2e golden path`.

### Task 10: docs + wiring polish

**Files:**
- Create: `docs/dev.md`
- Modify: `docs/plugins.md` if the capability surface table lists per-app required_caps; `README.md` feature list if it enumerates apps

**Interfaces:** `dev.md` covers: what `dev.setup` installs and where (paths, unit name, nohup fallback), the loopback-only security model (`--auth none` + SSH forward — why no password), `dev.open`/`dev.remote_ssh` UX (browser vs native VS Code), `dev.uninstall` approval gate, `release_url` override, Windows/macOS/Linux forward requirements (`ssh` client on PATH — inbox on all three).

- [ ] **Step 1–5:** write docs → spot-check commands → commit `docs(dev): remote-dev guide`.

---

## Done when

- `remotease serve` boots with `dev.*` caps + Dev page; "set up dev env on box N and open it" works end-to-end via UI or agent (`dev.setup` → `dev.open` → `http://127.0.0.1:<port>`).
- Wasm twin provides identical `dev.*` under `REMOTEASE_DEV_AS_PLUGIN=1`; `cargo build --bin dev_plugin --target wasm32-wasip1` succeeds.
- `dev.uninstall` is approval-gated; forward children are bounded and cleaned up; no key material ever leaves the managed dir.
- `cargo fmt`, `clippy -D warnings`, `cargo test --workspace`, `ui` vitest + build all green.

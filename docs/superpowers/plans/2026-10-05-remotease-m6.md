# Remotease M6 — OS-keychain secrets + Tauri desktop shell + cross-OS packaging Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship the deferred distribution work from spec §13/§12 — the secrets store's master passphrase moves to the OS keychain (with the `secrets.key` file kept as fallback + migration path), a Tauri desktop shell wraps `remotease serve` as a native window + tray app, and a release workflow produces per-OS binaries + desktop bundles.

**Architecture:** `remotease-secrets` gains a `KeyBackend` trait (`OsKeychain` via the `keyring` crate; `FileBackend` = today's `secrets.key` behavior) with an `auto` preference (keychain first, file fallback, write-through migration). The Tauri app lives at `desktop/` — deliberately **outside** the workspace globs so headless builds never pull webview deps — and is a thin shell: it spawns the real `remotease serve` (bundled sidecar, then PATH), health-polls it, and opens a webview at its loopback URL with the session token injected into `localStorage` (`remotease.session_token`, the key `ui/src/api.ts` already reads). Packaging extends `docs/ci.yml` with a release matrix for the bare binary and a Tauri bundle job per OS.

**Tech Stack:** `keyring` v3 (`apple-native`, `windows-native`, `sync-secret-service`), Tauri v2 (`WebviewUrl::External`, `tauri-plugin-shell` sidecar), GitHub Actions matrix (`softprops/action-gh-release`, `tauri-apps/tauri-action`).

**Spec:** `docs/superpowers/specs/2026-10-01-remotease-design.md` (§12 milestones, §13 deferred items) — plus the shipped reality of M1–M5 on this branch.

## Global Constraints

- Localhost-only API + bearer token; the desktop shell must not weaken this (webview loads `http://127.0.0.1:<bind>`, token injected into `localStorage` under `remotease.session_token` — never into the URL, never logged).
- No secret material in logs/audit/UI/test output. The keychain entry holds ONLY the master passphrase — same bytes `secrets.key` would hold — never an actual stored secret.
- Existing installs keep working: a `secrets.key` file that already exists must keep unlocking the same store (no re-encryption migration — the passphrase is the encryption key, so swapping where it LIVES changes nothing else).
- `desktop/` must not be under `crates/apps/*` or `crates/remotease-*` (workspace member globs) and must be listed in root `Cargo.toml` `exclude` — `cargo build --workspace` on a headless Linux box must still succeed without webview deps.
- Never touch `.github/workflows/` (push credential lacks `workflow` scope) — release workflow goes to `docs/release.yml` for the user to move, same as `docs/ci.yml`.
- The `keyring` dep must not break `wasm32-wasip1` guest builds or the existing matrix — it lands on `remotease-secrets` behind a non-default `keychain` feature enabled by `remotease-core`, not by default (plugin SDK guests never link the secrets crate, but keep the dep tidy anyway).
- Commits: no `--no-verify`, no `git add .` — stage explicit paths.
- Verification bar for every task: `cargo fmt --all`, `cargo clippy -p <crate> --all-targets -- -D warnings`, that crate's tests.

## Review Focus

- **Keychain unavailable/fails** (headless Linux, no dbus/Secret Service, locked macOS keychain): `auto` must degrade to the file backend with a warn log, never fail `serve` boot — test in Task 2.
- **`secrets.key` exists AND keychain has a key** (partial migration, two machines): the read order must prefer the keychain when `auto`, then file; whichever supplies the key is the one used — a wrong order silently decrypts nothing or double-writes — test in Task 2.
- **Keyring entry present but store blob belongs to a different passphrase**: `SecretStore::open` already errors on decrypt — the failure must surface as the boot error it is, not be masked by a fallback that writes a fresh key into `secrets.key` and silently re-encrypts a NEW store over nothing — test in Task 2 that a decrypt failure is never retried with a different backend.
- **Tauri child lifecycle**: closing the window / Quit must kill the `remotease serve` child so no orphan loopback server holds the data dir lock — test in Task 4 (assert the child PID is dead after quit).
- **Packaged app with no `remotease` on PATH and no bundled sidecar**: must error visibly in a dialog/log, not open a blank window — test in Task 3/4 (spawn failure path surfaces an error view or a panic-free message).

---

### Task 1: `KeyBackend` trait + file/keychain backends in `remotease-secrets`

**Files:**
- Create: `crates/remotease-secrets/src/master_key.rs`
- Modify: `crates/remotease-secrets/src/lib.rs` (module + exports), `crates/remotease-secrets/Cargo.toml` (optional `keyring` dep + `keychain` feature), root `Cargo.toml` (`keyring` workspace dep)
- Test: `crates/remotease-secrets/tests/master_key.rs`

**Interfaces:**
- Consumes: existing `SecretString` re-export (`crate::SecretString`).
- Produces (used by Task 2 + `remotease-core`):
  ```rust
  /// Where the master passphrase lives.
  pub trait KeyBackend: Send + Sync {
      fn get(&self) -> Result<Option<SecretString>, SecretsError>;
      /// Store `key`; `Ok(true)` if it took, `Ok(false)` if the backend is unavailable.
      fn put(&self, key: &SecretString) -> Result<bool, SecretsError>;
      fn name(&self) -> &'static str;
  }
  pub struct FileBackend { path: PathBuf }          // today's secrets.key (0600, create_new)
  pub struct OsKeychain { service: &'static str }   // keyring::Entry::new("dev.remotease", "master-key")
  /// Resolve the master key for `data_dir`: read order keychain → file
  /// (when `backends` lists both); generate once and write to the first
  /// backend that accepts it, write-through to the other on success.
  /// `backends` is ordered preference; empty slice = generate-only (tests).
  pub fn master_key(dir: &Path, backends: &[&dyn KeyBackend]) -> Result<SecretString, SecretsError>;
  pub fn os_keychain() -> Option<OsKeychain>; // cfg-gated; None on unsupported targets (wasm)
  ```
- `SecretsError` gains `Keychain(#[from] keyring::Error)` behind the feature, plus `NoPersistentBackend` (added during Task 2 review hardening): a generated key no backend persisted must fail boot rather than encrypt the store under an ephemeral passphrase the next boot cannot resolve.

- [ ] **Step 1: Write the failing tests**

In `tests/master_key.rs` (struct `MemBackend { cell: Mutex<Option<String>>, broken: bool }` implementing `KeyBackend`):
- `file_backend_round_trip`: `FileBackend::new(dir.join("secrets.key"))` — `get()`→`None`, `put("aa")`→`Ok(true)`, `get()`→`Some`, file perms `0o600` on unix.
- `master_key_prefers_keychain`: mem keychain seeded `"k"`, file seeded `"f"` → returns `"k"`.
- `master_key_falls_back_to_file_when_keychain_broken`: broken mem backend → returns the file's `"f"`, no panic.
- `master_key_write_through`: empty mem keychain + fresh dir → `master_key` returns a 64-char hex key, BOTH backends hold it after.
- `master_key_generate_only`: `master_key(&dir, &[])` → 64 hex chars, no file written.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p remotease-secrets --test master_key`
Expected: FAIL — `master_key` unresolved.

- [ ] **Step 3: Implement `master_key.rs`**

- `FileBackend` reuses the exact write pattern from `remotease-core::secrets_passphrase` (create_new, unix `0o600`, trim on read) — move that logic here, main.rs will consume it.
- `OsKeychain` wraps `keyring::Entry::new("dev.remotease", "master-key")`: `get_password` → `Ok(Some(_))`, `Err(NoEntry)` → `Ok(None)`, other err → `Err(Keychain)`; `set_password` → `Ok(true)`, `Err(NoEntry)`/unavailable kinds → `Ok(false)`, else `Err`. Feature-gate the impl + `SecretsError::Keychain` on `keychain`; `os_keychain()` returns `Some` only when the feature is on and `cfg!(not(target_arch = "wasm32"))`.
- `master_key`: iterate `backends` in order — first `get()` returning `Some` wins (skip `Err` with `tracing::warn!`, never the key value). If none: generate 32 random bytes → hex (existing pattern), `put` into the first backend whose `put` returns `Ok(true)` and then try the rest for write-through (best-effort, warn on failure).
- Cargo: root `workspace.dependencies` adds `keyring = { version = "3", default-features = false, features = ["apple-native", "windows-native", "sync-secret-service"] }`; `remotease-secrets` gets `keyring = { workspace = true, optional = true }` + `[features] keychain = ["dep:keyring"]`.

- [ ] **Step 4: Run tests + fmt/clippy to verify they pass**

Run: `cargo test -p remotease-secrets` and `cargo clippy -p remotease-secrets --all-targets --features keychain -- -D warnings`
Expected: PASS, no warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/remotease-secrets Cargo.toml Cargo.lock
git commit -m "feat(secrets): KeyBackend trait + file/OS-keychain master-key backends"
```

---

### Task 2: Wire backend selection into `remotease-core` boot

**Files:**
- Modify: `crates/remotease-core/src/main.rs` (`secrets_passphrase` → `master_key` call), `crates/remotease-core/src/config.rs` or wherever `Config` lives (`secrets_backend: Option<String>` field, `REMOTEASE_SECRETS_BACKEND` env), `crates/remotease-core/Cargo.toml` (`remotease-secrets` `keychain` feature)
- Test: `crates/remotease-core/tests/` — extend `config.rs` for the new field; new `master_key.rs` integration test driving `serve`'s store open through a tempdir.

**Interfaces:**
- Consumes: `remotease_secrets::{master_key, FileBackend, KeyBackend, os_keychain}` (Task 1).
- Produces: config `secrets.backend` ∈ `auto` (default) | `keychain` | `file`; boot builds `[OsKeychain?, FileBackend]` accordingly — `keychain` with no `os_keychain()` = boot error naming the missing backend (explicit user ask, not silent downgrade); `auto` orders keychain-first-file-second.

- [ ] **Step 1: Failing tests**

- `secrets_backend_defaults_auto`: config without the field → `auto`.
- `secrets_backend_file_skips_keychain`: `backend=file` + a keychain would-be-available env → only the file path is consulted (assert via `master_key` writing `secrets.key` while a poisoned fake keychain was registered — or simpler: assert the built backend list order/kind via a `fn backends_for(cfg) -> Vec<&str>` the test can name).
- `keychain_backend_unavailable_errors`: `backend=keychain` with `os_keychain()→None` → boot error mentioning `keychain`.
- Migration e2e: dir with pre-existing `secrets.key` → `master_key` returns it unchanged (same bytes → same store decrypts).

- [ ] **Step 2: Run to fail** — `cargo test -p remotease-core` FAILs on the missing field/fn.

- [ ] **Step 3: Implement**

`Config` gets `secrets_backend: Option<String>` (serde `default`, env `REMOTEASE_SECRETS_BACKEND` overrides); `main.rs` replaces `secrets_passphrase` with:
```rust
let backends: Vec<Box<dyn KeyBackend>> = backends_for(&config); // ordered per secrets_backend
let passphrase = master_key(&config.data_dir, &backends.iter().map(|b| b.as_ref()).collect::<Vec<_>>())?;
```
`backends_for` is a small pure fn returning the ordered backend kind list — testable without a keychain. Log the chosen backend at boot (`tracing::info!("secrets master key: {backend}")` — backend name only, never the key).

- [ ] **Step 4: Run to pass** — `cargo test -p remotease-core`, `cargo clippy -p remotease-core -- -D warnings`.

- [ ] **Step 5: Commit** — `git add crates/remotease-core crates/remotease-secrets && git commit -m "feat(core): OS-keychain master-key backend, secrets.backend config"`.

---

### Task 3: `desktop/` Tauri shell — spawn serve, health-poll, open webview

**Files:**
- Create: `desktop/Cargo.toml`, `desktop/tauri.conf.json`, `desktop/src/main.rs`, `desktop/src/serve.rs`, `desktop/build.rs`, `desktop/icons/` (32×32 + 128×128 placeholder PNGs), root `Cargo.toml` `exclude = ["desktop"]`
- Test: `desktop/src/serve.rs` unit tests (in-file `#[cfg(test)]`) — no Tauri runtime needed for the spawn/poll logic.

**Interfaces:**
- Produces (Task 4 consumes):
  ```rust
  /// Running `remotease serve` child + its bind/token.
  pub struct ServeChild { pub child: Child, pub url: String, pub token: String }
  /// Spawn `exe` (`--data-dir <data_dir> serve`), health-poll
  /// `http://127.0.0.1:<port>/api/health` up to 30s, return handle or error.
  pub async fn spawn_serve(exe: &Path, data_dir: &Path) -> Result<ServeChild>;
  /// Locate the platform binary: bundled sidecar dir → `remotease`/`remotease.exe`
  /// next to current_exe → PATH.
  pub fn find_binary(bundled: Option<&Path>) -> Option<PathBuf>;
  /// localStorage init script that seeds `remotease.session_token`.
  pub fn init_script(token: &str) -> String;
  ```
- `serve.rs` is platform-agnostic Rust (no tauri imports) so it compiles/tests headless; `main.rs` holds all `tauri::*` use.

- [ ] **Step 1: Failing tests** (in `serve.rs` `mod tests`; spawn a real `sh`-script fake `remotease` that serves a stub health endpoint via `nc`/`python3 -m http.server` — simplest reliable fake: a tiny compiled test binary is overkill; instead test `find_binary` precedence with tempdir files, `init_script` output shape, and `spawn_serve` against a `remotease` fixture script that prints `session token: <tok>` and sleeps — parse the token from stdout, matching how `main.rs` prints it today).

- [ ] **Step 2: Run to fail** — `cargo test --manifest-path desktop/Cargo.toml` FAILs (functions missing). NOTE: desktop is its own workspace — `cargo test` there, never `cargo test --workspace`.

- [ ] **Step 3: Implement**

- `spawn_serve`: `tokio::process::Command` (kill_on_drop), `--data-dir`, env `REMOTEASE_HOME` unset; read one stdout line `session token: …` (the binary already prints it), then poll `/api/health` to ready. `find_binary`: `bundled` → `current_exe` sibling → `which` PATH scan (hand-rolled `PATH` split + exec-bit check; no new dep).
- `main.rs` (tauri v2, `tauri::Builder`): `.setup()` resolves `find_binary` → error dialog path returns a minimal window pointing at a `data:text/plain` error page if absent (Review Focus #5) → `spawn_serve` → `WebviewWindowBuilder::new(&app, "main", WebviewUrl::External(url))` with `.initialization_script(&init_script(&token))` + title `Remotease`.
- `tauri.conf.json`: `identifier: "dev.remotease.app"`, `app.windows: []` (created programmatically), `bundle.externalBin: ["remotease"]` for the packaged case, `frontendDist: "gen-placeholder"` not needed when windows are created at runtime — omit `build.frontendDist`/`devUrl` entirely and set `"build": {}` minimal; icons listed for the bundle.
- Icons: generate two flat PNGs programmatically (a `tiny PPM→PNG` via `std::fs::write` of a hand-encoded minimal PNG is fine — e.g. write the 1×1-base64 PNG pattern scaled entries; `tauri` accepts any PNG for dev).

- [ ] **Step 4: Run to pass + cargo check the tauri build**

Run: `cargo test --manifest-path desktop/Cargo.toml` then `cargo check --manifest-path desktop/Cargo.toml` — on this Linux box install webview deps first if missing (`libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev` via apt without sudo if already permitted, else note the check can't run and rely on CI; log which happened).
Expected: tests pass; `cargo check` compiles `desktop` (or documented dep gap).

- [ ] **Step 5: Commit** — `git add desktop/ Cargo.toml && git commit -m "feat(desktop): tauri shell — spawn serve, health-poll, webview to loopback UI"`.

---

### Task 4: Desktop lifecycle — tray, close semantics, child cleanup

**Files:**
- Modify: `desktop/src/main.rs`, `desktop/tauri.conf.json` (tray icon entry)
- Test: `desktop/src/serve.rs` — `kill_on_drop` proof test + `spawn_serve` failure path.

**Interfaces:**
- Consumes: Task 3's `ServeChild`, `spawn_serve`, `find_binary`, `init_script`.
- Produces: `fn shutdown(child: &mut ServeChild)` — idempotent kill+wait used by both window-close and tray-Quit.

- [ ] **Step 1: Failing tests**

- `spawn_failure_yields_error_not_panic`: `spawn_serve` on a fixture binary that exits(1) immediately → `Err` mentioning exit.
- `shutdown_kills_child`: spawn a `sleep 60` fixture → `shutdown` → `child.try_wait()` reports exited.
- `shutdown_idempotent`: calling it twice is `Ok` twice.

- [ ] **Step 2: Run to fail.**

- [ ] **Step 3: Implement**

- `shutdown`: `child.kill().await` + `wait`, second call no-ops.
- `main.rs`: `TrayIconBuilder` with Show (focus/create main window) + Quit (shutdown child → `app.exit(0)`); main window `CloseRequested` → hide-to-tray? **No** — close means quit (simplest correct: `event.api().prevent_close()` NOT used; on destroy run `shutdown`). Register the shutdown on `RunEvent::ExitRequested` too so any quit path cleans up.

- [ ] **Step 4: Run to pass** + `cargo check --manifest-path desktop/Cargo.toml`.

- [ ] **Step 5: Commit** — `git add desktop && git commit -m "feat(desktop): tray, quit-kills-serve lifecycle"`.

---

### Task 5: Release packaging — per-OS binary artifacts + Tauri bundles

**Files:**
- Create: `docs/release.yml` (release workflow the user moves to `.github/workflows/`), `scripts/package.sh`
- Modify: `docs/ci.yml` only if the release bits fit there better — prefer a separate `docs/release.yml` so `ci.yml` stays the move-ready CI file.
- Test: `scripts/package.sh` run locally producing a tarball; the workflow is reviewed statically (act-less — no local GitHub runner).

**Interfaces:**
- `scripts/package.sh [target-triple]`: `cargo build --release -p remotease` (+ wasm guests), stages `remotease[.exe]` + `plugins/*.wasm` + `docs/`, emits `dist/remotease-<version>-<triple>.tar.gz` (or `.zip` on windows — script is bash so windows packaging is CI's zip step).
- `docs/release.yml` `on: workflow_dispatch` + `tags: [v*]`; matrix `ubuntu-latest`/`windows-latest`/`macos-latest`: build → artifact upload; a second `desktop` matrix job installs tauri deps + builds `desktop/` bundles (`tauri-action`).

- [ ] **Step 1: Write `scripts/package.sh` + test it produces a tarball**

Run: `bash scripts/package.sh` → `dist/remotease-*-x86_64-unknown-linux-gnu.tar.gz` exists and `tar -tzf` lists `remotease`. (Build flag `--locked`? No — repo has a lockfile but keep `--release` only.)

- [ ] **Step 2: Write `docs/release.yml`**

Jobs: `binary` (per-OS build of `remotease` + wasm guests, `package.sh`/`Compress-Archive`, upload-artifact); `desktop` (per-OS `pnpm`-less build — tauri CLI via `cargo install tauri-cli --locked` or `tauri-apps/tauri-action@v0` which handles it, windows `npm i -g` not needed since frontend is external-URL; Linux job `sudo apt-get install -y libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev` first). `softprops/action-gh-release` attaches artifacts on tag pushes.
Header comment in the file: `# NOTE: move to .github/workflows/release.yml — Devin's credential cannot push there.`

- [ ] **Step 3: Commit** — `git add docs/release.yml scripts/package.sh && git commit -m "feat(packaging): per-OS release matrix + desktop bundles (docs/release.yml)"`.

---

### Task 6: Docs — keychain backend, desktop shell, packaging

**Files:**
- Modify: `README.md` (install/run sections: `remotease` binary, `remotease-desktop` app, `secrets.backend` config), `docs/desktop.md` (new: what the shell does, tray, where logs/data live per OS)
- Test: none beyond the docs' own commands — every command in README/desktop.md must be one that exists (cross-check `remotease --help`, `desktop` build steps, `scripts/package.sh`).

- [ ] **Step 1:** Write `docs/desktop.md` + README section — secrets backend table (`auto`/`keychain`/`file`, per-OS store names), desktop app flow (bundled `remotease` sidecar → `serve` → webview), packaging (release workflow + `scripts/package.sh`).

- [ ] **Step 2:** Verify each documented command exists (`cargo run -- --help`, `bash scripts/package.sh --help` or the real run, config field names match `config.rs`).

- [ ] **Step 3: Commit** — `git add README.md docs/desktop.md && git commit -m "docs: keychain secrets, desktop shell, release packaging"`.

---

## Self-review notes

- Coverage: keychain (T1+T2), Tauri shell (T3+T4), packaging (T5), docs (T6) — all §13 deferred items named in the milestone brief are present; no extra surface (no auto-updater, no signing — say so in the PR).
- Type consistency: `ServeChild`/`spawn_serve`/`find_binary`/`init_script`/`shutdown`/`master_key`/`KeyBackend`/`FileBackend`/`OsKeychain`/`os_keychain`/`backends_for` are consistent across tasks.
- Review Focus lines each have their test named in the owning task.

# Remotease M7 — Production polish: UI overhaul + agent-CLI bootstrap + release hardening Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move Remotease from "functional internal tool" to polished product: a real design system with dark/light theming applied across every page, a first-run onboarding flow, a consistent notification + error UX, terminal polish, a working one-click agent-CLI bootstrap (standalone Node download + managed CLI install so `claude` works on a clean machine), and desktop/release hardening (single instance, window state, updater scaffolding).

**Architecture:** `ui/src/ui/` — a small hand-rolled component library (no dep adds: Button/Card/Input/Badge/Spinner/EmptyState/Toaster + CSS custom-property tokens with `prefers-color-scheme` dark theme) that every page migrates to. Onboarding is a state-driven wizard shown when inventory is empty and no provider is linked. `remotease-platform-caps` gains a `cli.bootstrap` capability that downloads a **pinned** standalone Node.js dist tarball into `<data-dir>/runtime/` and installs the agent CLI package into a managed prefix — spawned local shells get the managed dirs prepended to PATH. Desktop gets single-instance + window-state persistence + updater plugin scaffolding (config only; signing keys are the user's).

**Tech Stack:** React 18 + vitest + xterm addons (`@xterm/addon-search`), `reqwest` (rustls) + `sha2` checksum verification for the node download, `tauri-plugin-{single-instance,window-state,updater}`.

**Spec:** `docs/superpowers/specs/2026-10-01-remotease-design.md` — plus the M6 milestone state on `shubh/LBI-6` (this branch's base).

## Global Constraints

- No new **runtime** npm dependency without justification in the PR — `@xterm/addon-search` is explicitly approved by this plan; anything else must be argued.
- Localhost+bearer API; no secret material in logs/audit/UI/errors. `cli.bootstrap` output may report versions/paths, never tokens.
- Downloads MUST be pinned + checksum-verified: node dist URL + SHA256 constants live in one place (`remotease-platform-caps/src/node_dist.rs`); a `sha256` mismatch fails the cap, never installs.
- Never touch `.github/workflows/` — `docs/ci.yml`/`docs/release.yml` only.
- UI changes keep the existing API surface (`ui/src/api.ts`) — new backend surface goes through the capability registry (`cli.bootstrap`, `cli.status`), not ad-hoc REST routes.
- The `desktop/` workspace stays tauri-free in `serve.rs`; plugin wiring lives in `main.rs`/`tauri.conf.json`/`Cargo.toml` only — it still cannot compile on this box without webview deps, so desktop tasks verify with `cargo test --manifest-path` + `cargo check` **only if** webview deps are present, else note it.
- Vitest coverage: every new component/util gets a test; migrated pages keep their existing tests passing.
- Commits: no `--no-verify`, no `git add .`.

## Review Focus

- **Bootstrap on a clean machine** (no node/npm/aider/claude): `cli.bootstrap` must succeed offline-of-apt — test asserts the managed prefix layout and PATH prelude order, not a real download (download behind `#[cfg]` or env-gated e2e).
- **Partial download/corrupt tarball**: checksum mismatch or truncated file must fail cleanly and leave no half-installed prefix (tempdir → rename pattern) — test in Task 4.
- **PATH precedence**: managed runtime dir must precede but not replace the user's PATH — a user's own node still wins nothing/loses nothing; assert the prelude string shape.
- **Onboarding must not trap**: any step skippable, escape hatch always reachable, deep links (e.g. `/fleet`) still land — test.
- **Theme switch mid-session**: `prefers-color-scheme` change + manual override must not leave half-styled UI — token-based theming means no per-component color constants; review enforces.

---

### Task 1: Design-system foundation — tokens + core components

**Files:**
- Create: `ui/src/ui/tokens.css` (custom properties), `ui/src/ui/index.ts` (barrel), `ui/src/ui/Button.tsx`, `ui/src/ui/Card.tsx`, `ui/src/ui/Input.tsx`, `ui/src/ui/Badge.tsx`, `ui/src/ui/Spinner.tsx`, `ui/src/ui/EmptyState.tsx`, `ui/src/ui/Toaster.tsx`
- Modify: `ui/src/styles.css` (slim to token consumption + layout shell), `ui/src/main.tsx` (import tokens)
- Test: `ui/src/ui/ui.test.tsx`

**Interfaces:**
- Consumes: nothing new — pure UI layer.
- Produces (Tasks 2/3/6 consume):
  ```tsx
  export function Button({variant: 'primary'|'secondary'|'danger'|'ghost', size?: 'sm'|'md', loading?: boolean, ...rest}) // <button>
  export function Card({title?, actions?, children})
  export function Input({label, error?, hint?, ...rest}) // <input> w/ label+error
  export function Badge({tone: 'ok'|'warn'|'err'|'info'|'muted', children})
  export function Spinner({size})
  export function EmptyState({title, hint, action?: ReactNode})
  export function Toaster() // mounts once; listens on window 'remotease:toast' CustomEvent
  export function toast(kind: 'ok'|'err'|'info', message: string) // fire-and-forget helper
  ```
- Tokens: `--bg`, `--bg-elev`, `--fg`, `--fg-muted`, `--border`, `--accent`, `--ok/--warn/--err`, radii, spacing scale, `--font-mono`; `@media (prefers-color-scheme: dark)` overrides + `data-theme="light|dark"` attr override on `<html>`.

- [ ] **Step 1: Write the failing tests** — render each component (vitest + jsdom, existing test setup), assert: Button variants map to classes/disabled-when-loading; Input renders label+error and `aria-invalid`; Toaster shows a toast fired via `toast()` and auto-dismisses (fake timers); EmptyState renders action slot; tokens.css defines both light defaults and dark overrides (read the file text or assert `getComputedStyle` is overkill — a static-content regex assertion is fine).

- [ ] **Step 2: Run to fail** — `cd ui && npx vitest run src/ui`

- [ ] **Step 3: Implement** components + tokens. Toaster: module-level `window.dispatchEvent(new CustomEvent('remotease:toast', {detail}))`; `Toaster` listens, keeps a queue with `setTimeout` dismissal + close button.

- [ ] **Step 4: Run to pass** — vitest + `npm run build`.

- [ ] **Step 5: Commit** — `git add ui/ && git commit -m "feat(ui): design tokens + core component library"`.

---

### Task 2: Migrate App shell + all pages onto the design system

**Files:**
- Modify: `ui/src/App.tsx` (sidebar layout, page header pattern, token gate restyle), `ui/src/pages/*.tsx` (all 7 pages consume `ui/` components — replace raw `<button>/<input>/<table>` styling), `ui/src/styles.css`
- Test: existing `*.test.tsx` must keep passing (update assertions where they pinned old markup); add `App.onboarding.test.tsx` cases in Task 3, not here.

**Interfaces:**
- Consumes: Task 1 components.
- Produces: `PageHeader({title, actions?})` exported from `ui/`; every page's root = `<Card>`/`PageHeader` + consistent `Stack` gap pattern (`<div className="stack">`).

- [ ] **Step 1: Update failing tests where they assert old classes**, then implement the migration page by page — sidebar nav (active state via aria-current), TokenGate on the new system, JobView log pane uses `--font-mono`.

- [ ] **Step 2: `npx vitest run` green + `npm run build`.**

- [ ] **Step 3: Commit** — `git add ui/ && git commit -m "refactor(ui): migrate shell and pages onto design system"`.

---

### Task 3: First-run onboarding + empty states

**Files:**
- Modify: `ui/src/App.tsx` (onboarding gate above nav), `ui/src/pages/*.tsx` (EmptyState everywhere a list can be empty)
- Create: `ui/src/Onboarding.tsx` (3-step wizard: Welcome → "Link a provider" OR "Import a VPS" → done → lands on Inventory)
- Test: `ui/src/App.onboarding.test.tsx`

**Interfaces:**
- Consumes: `api` (existing `listVps`, provider list), Task 1/2 components.
- Produces: `needsOnboarding(vpsCount, providerCount) -> bool`; `Onboarding({onDone})` wizard; localStorage flag `remotease.onboarded`.

- [ ] **Step 1: Failing tests** — `shows onboarding when inventory empty and no providers`, `skips when either exists`, `wizard step navigation + skip lands on Inventory and sets flag`, `deep-linkable: flag set + vps exist → nav renders directly`.

- [ ] **Step 2: Run to fail.**

- [ ] **Step 3: Implement** — App checks `remotease.onboarded` flag + fetches inventory/provider state on token ready; wizard steps are skippable (each has "Skip" → next/done). EmptyState added to Inventory/Marketplace/Fleet/Jobs/Dev list-empty renders.

- [ ] **Step 4: Run to pass.**

- [ ] **Step 5: Commit** — `git add ui/ && git commit -m "feat(ui): first-run onboarding wizard + empty states"`.

---

### Task 4: Agent-CLI bootstrap — pinned node dist + managed CLI install

**Files:**
- Create: `crates/remotease-platform-caps/src/node_dist.rs` (pinned URLs+SHA256s per OS/arch), `crates/remotease-platform-caps/src/cli_bootstrap.rs`
- Modify: `crates/remotease-platform-caps/src/lib.rs` (register `cli.bootstrap`, `cli.status`), `crates/remotease-shell/src/lib.rs` (local shell spawn prepends managed runtime dir to PATH), `ui/src/api.ts` + `ui/src/pages/Terminal.tsx` (install-and-launch UX when CLI missing)
- Test: `crates/remotease-platform-caps/tests/cli_bootstrap.rs`

**Interfaces:**
- Produces:
  - `cli.status` → `{node: bool, clis: {claude: bool, devin: bool, aider: bool, codex: bool, gemini: bool}}` — checks managed prefix + PATH.
  - `cli.bootstrap {cli: "claude"}` → downloads pinned node tarball to `<data-dir>/runtime/node-<ver>-<os>-<arch>/` iff managed node absent, then `<managed>/npm install -g <pkg>` into managed prefix; returns `{installed: bool, version}`. Runs as a **job** (multi-minute download) with `requires_approval` on first use per CLI.
  - `remotease-shell`: `CliKind::spawn_args` gains a `path_prelude(&data_dir)` — managed `<runtime>/node/bin` + `<runtime>/cli/bin` prepended to child env PATH.
- `node_dist.rs` constants: `NODE_VERSION = "22.x"` pinned, `sha256` per `linux-x64|macos-arm64|windows-x64`, official `nodejs.org/dist` URLs. Download via `reqwest` + streaming sha2 verify + tempdir-then-rename.

- [ ] **Step 1: Failing tests** — `cli_status_reports_absent_when_clean` (fresh data-dir); `bootstrap_plan_pins_node_version` (pure fn `plan()` returns url+sha for host triple); `install_rejects_checksum_mismatch` (fixture bytes + wrong hash → error, prefix absent); `path_prelude_orders_managed_first`.

- [ ] **Step 2: Run to fail** — `cargo test -p remotease-platform-caps`.

- [ ] **Step 3: Implement** — download+verify+extract behind `cli.bootstrap` job; real-download e2e gated on `REMOTEASE_E2E_NET=1` (off by default, so tests never hit the network).

- [ ] **Step 4: Run to pass.**

- [ ] **Step 5: Commit** — `git add crates/remotease-platform-caps crates/remotease-shell ui/ && git commit -m "feat(clis): managed node bootstrap + one-click agent-CLI install"`.

---

### Task 5: Terminal polish — reconnect indicator, search, CLI picker state

**Files:**
- Modify: `ui/src/pages/Terminal.tsx`, `ui/package.json` (`@xterm/addon-search`)
- Test: `ui/src/pages/Terminal.test.tsx` extensions

**Interfaces:**
- Consumes: Task 4 `cli.status` for picker badges; Task 1 components.

- [ ] **Step 1: Failing tests** — ws-close shows a status banner + reconnect affordance; CLI picker rows show installed/not-installed badge; Ctrl+F opens search box (assert `SearchAddon` registered — mock the addon).

- [ ] **Step 2: Implement** — wire `@xterm/addon-search`, connection-state pill, `cli.status` fetch per picker render.

- [ ] **Step 3: Commit** — `git add ui/ && git commit -m "feat(ui): terminal search, reconnect banner, CLI install badges"`.

---

### Task 6: Desktop hardening — single instance, window state, updater scaffolding

**Files:**
- Modify: `desktop/Cargo.toml`, `desktop/tauri.conf.json`, `desktop/src/main.rs`
- Test: `desktop` crate unit coverage stays headless — test the pure helpers (e.g. `single_instance` arg handling is trivial; keep to what compiles headless).

- [ ] **Step 1: Implement** — add `tauri-plugin-single-instance` (second launch focuses the existing window instead of spawning a second `serve` — a lock must be registered BEFORE `setup` spawns), `tauri-plugin-window-state` (persist size/position), `tauri-plugin-updater` config stub with `endpoints` pointing at release assets and a placeholder `pubkey` + comment that the real key is set at signing time; **updater stays disabled-by-default** until keys exist (`"active": false`).

- [ ] **Step 2: Verify** — `cargo test --manifest-path desktop/Cargo.toml` + `cargo check` only if webview deps exist (note the outcome either way in concerns).

- [ ] **Step 3: Commit** — `git add desktop/ && git commit -m "feat(desktop): single-instance, window state, updater scaffolding"`.

---

### Task 7: Accessibility sweep + release/docs polish

**Files:**
- Modify: `ui/src/**` (aria labels on icon buttons, `aria-current` on nav, `role=alert` on Toaster/inline errors, `prefers-reduced-motion` CSS guard), `docs/ci.yml` (desktop job installs webview deps + runs `cargo check -p` desktop crate if feasible in CI; else a comment documenting why), `docs/desktop.md`, `README.md`
- Test: `ui/src/App.a11y.test.tsx` — nav buttons have accessible names, token gate input labeled, toast has `role=status`.

- [ ] **Step 1:** a11y test fails on current markup gaps.

- [ ] **Step 2:** Fix attributes; docs updated (onboarding screenshot description, cli.bootstrap flow, updater disabled-by-default note).

- [ ] **Step 3: Commit** — `git add ui/ docs/ README.md && git commit -m "feat(ui): accessibility pass + release polish docs"`.

---

## Self-review notes

- Coverage: design system (T1), migration (T2), onboarding+empty states (T3), CLI bootstrap (T4), terminal polish (T5), desktop hardening (T6), a11y+docs (T7). Deferred-by-design: signing keys (needs user's certs), real plugin marketplace trust model (M8), telemetry (needs a decision on backend).
- Interfaces consistent: `cli.bootstrap`/`cli.status` names used identically in T4 files + T5 consumer; `remotease.onboarded` flag only in T3.

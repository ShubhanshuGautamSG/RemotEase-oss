# Plan: 2026-10-26-ui-cleanup-and-job-cancel

## Save as
- `docs/superpowers/plans/2026-10-26-ui-cleanup-and-job-cancel.md`
- Subagent task briefs, reviews, and other intermediates live in `.superpowers/sdd/2026-10-26-ui-cleanup-and-job-cancel/` (gitignored).

## Goal
Add a manual job-stop control, make every data/table card app-wide collapsible with persisted state, and move theme/update-check controls into a gear-icon Settings modal.

## Architecture
Backend: a new `JobState::Cancelled` terminal state plus a cooperative cancel flag checked inside `JobRunCtx::checkpoint`/`log` — no hard task abort. Frontend: one opt-in prop pair (`collapsible`, `storageKey`) on the existing shared `Card` component rolled out to all current call sites; a new `SettingsModal` extracted from the sidebar footer, opened by a new header gear button.

## Tech stack
Rust (axum, sqlx, tokio), React/TypeScript (Vite, Vitest, Testing Library).

## Spec
- `docs/superpowers/specs/2026-10-25-ui-cleanup-and-job-cancel-design.md`

## Constraints
- No hard abort of in-flight provider calls (cooperative cancel only).
- `Cancelled` must never be auto-resumed by `resume_pending` (only `Interrupted` is).
- `collapsible` is opt-in — existing `<Card>` call sites with no new props must render identically.
- Reuse existing `Dialog`, `Button`, `Badge` components; no new UI primitives beyond what's specified.

## Tasks

### Task 1: `JobState::Cancelled` variant
- Files: modify `crates/remotease-jobs/src/store.rs`
- RED: in `crates/remotease-jobs/tests/runner.rs` add `#[tokio::test] async fn cancelled_state_round_trips_through_store()` — `JobStore::insert` a row, `set_state(id, &JobState::Cancelled)`, `get(id)`, assert `state == JobState::Cancelled`. Fails to compile (`Cancelled` doesn't exist).
- GREEN: add `Cancelled` to the `JobState` enum, `as_str` → `"cancelled"`, `parse` match arm `"cancelled" => JobState::Cancelled`.
- Verify: `cargo test -p remotease-jobs cancelled_state_round_trips_through_store`
- Success: test passes.

### Task 2: `JobError::NotCancellable`
- Files: modify `crates/remotease-jobs/src/store.rs`
- RED: none needed yet (used by Task 3) — add the variant directly since it's a pure type addition with no behavior; covered transitively by Task 3/4's tests.
- GREEN: add `#[error("job {0} is not cancellable (already terminal)")] NotCancellable(i64)` to `JobError`.
- Verify: `cargo build -p remotease-jobs`
- Success: compiles.

### Task 3: `Jobs::cancel` — queued/running job
- Files: modify `crates/remotease-jobs/src/runner.rs`, test in `crates/remotease-jobs/tests/runner.rs`
- RED: add a `SlowHandler` (checkpoints "step1" then waits on an `Arc<Notify>` before "step2", then returns Ok) and `#[tokio::test] async fn cancel_running_job_stops_before_next_checkpoint()`: submit with `requires_approval=false`, wait for `Running`, call `h.jobs.cancel(id)`, release the handler's notify, `wait_for` state `Cancelled`. Fails: no `cancel` method.
- GREEN: add `cancels: Mutex<HashSet<i64>>` to `JobsInner`; add `Jobs::cancel(&self, id: JobId) -> Result<(), JobError>` that loads the record, errors `NotCancellable` unless state is `Queued`/`Running`/`AwaitingApproval`, else inserts into `cancels`. In `JobRunCtx::checkpoint` and `JobRunCtx::log`, check `self.inner.cancels.lock()...contains(&self.id.0)` at entry; if set, return `Err(CapabilityError::Internal(JOB_CANCELLED.to_string()))` (a new `const JOB_CANCELLED: &str = "job cancelled by user"`). In `run_job`'s `match outcome`, add an arm before the generic `Err(e)` arm: `Err(CapabilityError::Internal(msg)) if msg == JOB_CANCELLED => { let _ = self.append_log(id, "job cancelled by user").await; self.finish(id, &meta, JobState::Cancelled).await; }`. In `finish`, add `self.cancels.lock().expect(...).remove(&id.0);` alongside the other per-job map cleanups.
- Verify: `cargo test -p remotease-jobs cancel_running_job_stops_before_next_checkpoint`
- Success: test passes.

### Task 4: `Jobs::cancel` — job parked at approval
- Files: modify `crates/remotease-jobs/src/runner.rs`, test in `crates/remotease-jobs/tests/runner.rs`
- RED: `#[tokio::test] async fn cancel_awaiting_job_wakes_and_finishes_cancelled()` — submit `GateHandler` with `requires_approval=true`, wait for `AwaitingApproval`, call `h.jobs.cancel(id)`, `wait_for` state `Cancelled` (not `Done`). Fails: cancel never wakes the parked `notify.notified()` wait, so the job would hang instead of reaching `Cancelled` within the `wait_for` timeout.
- GREEN: in `Jobs::cancel`, when the loaded record is `AwaitingApproval`, after inserting into `cancels`, fetch the job's `approval_notify` and call `notify.notify_one()`. In `JobRunCtx::checkpoint`'s gated branch, after waking from `tokio::select!` (either branch), check the cancels set before treating the wake as an approval: if cancelled, return `Err(CapabilityError::Internal(JOB_CANCELLED.to_string()))` instead of logging "approved at checkpoint" / setting `gate_passed`.
- Verify: `cargo test -p remotease-jobs cancel_awaiting_job_wakes_and_finishes_cancelled`
- Success: test passes.

### Task 5: cancel on a terminal job errors; `resume_pending` never touches `Cancelled`
- Files: test in `crates/remotease-jobs/tests/runner.rs`
- RED: `#[tokio::test] async fn cancel_terminal_job_is_rejected_and_survives_restart()` — run a job to `Done`, assert `h.jobs.cancel(id)` is `Err`; separately, cancel an `AwaitingApproval` job to `Cancelled`, then call `h.jobs.resume_pending()`, re-`get(id)`, assert state is still `Cancelled` (not `Interrupted`).
- GREEN: none expected — Task 3/4's `NotCancellable` guard and `interrupt_inflight`'s `WHERE state IN ('queued','running','awaiting')` already satisfy this; this task is a regression-locking test only.
- Verify: `cargo test -p remotease-jobs cancel_terminal_job_is_rejected_and_survives_restart`
- Success: test passes with no production-code change (confirms Tasks 3/4 didn't need one).

### Task 6: `POST /api/jobs/{id}/cancel` route
- Files: modify `crates/remotease-web/src/routes.rs`, `crates/remotease-web/src/lib.rs`; test in `crates/remotease-web/tests/` (match existing job-route test file's name/pattern)
- RED: add an integration test posting to `/api/jobs/{id}/cancel` for a running job, asserting `200` and the job's state is `cancelled` on a follow-up `GET /api/jobs/{id}`; a second cancel call on the now-terminal job asserts `409`. Fails: route doesn't exist (404).
- GREEN: add `pub async fn cancel_job(State(state): State<AppState>, Path(id): Path<i64>) -> Response` calling `state.jobs.cancel(JobId(id))`, mapping `Ok` to `Json(json!({"ok": true}))` and `Err` through `job_error` (add `JobError::NotCancellable(_) => (StatusCode::CONFLICT, "conflict")` to `job_error`'s match). Register `.route("/jobs/{id}/cancel", axum::routing::post(routes::cancel_job))` next to the approve route in `lib.rs`.
- Verify: `cargo test -p remotease-web cancel_job` (adjust to the actual test fn name)
- Success: test passes.

### Task 7: frontend `JobState`/`api.cancelJob`
- Files: modify `ui/src/api.ts`; test in `ui/src/api.test.ts`
- RED: add a test asserting `api.cancelJob(1)` POSTs to `/api/jobs/1/cancel` (mirror the existing `approveJob` test's fetch-mock pattern). Fails: no `cancelJob` export, and `'cancelled'` isn't a valid `JobState.state` literal yet.
- GREEN: add `'cancelled'` to the `{ state: 'queued' | 'running' | 'done' | 'interrupted' | 'cancelled' }` union in `JobState`; add `cancelJob: (id: number) => request<{ ok: boolean }>(\`/api/jobs/${id}/cancel\`, { method: 'POST' })` to the `api` object.
- Verify: `npm --prefix ui test -- api.test.ts`
- Success: test passes.

### Task 8: "Stop job" button in `JobView`
- Files: modify `ui/src/pages/JobView.tsx`; test in a new `ui/src/pages/JobView.test.tsx` (or extend it if one already exists — check first)
- RED: render `JobView` with a mocked `api.getJob` returning a `running` job; assert a "Stop job" button is present; click it, confirm the resulting `Dialog` (reuse the existing confirm-dialog pattern seen in `Fleet.tsx`/`Marketplace.tsx`), click confirm, assert `api.cancelJob` was called with the job id. Also assert the button is absent when the mocked job state is `done`.
- GREEN: add `stopping`/`confirmStop` state; a "Stop job" `<Button variant="danger">` next to/below the existing approval banner, shown when `job.state.state` is `'queued' | 'running' | 'awaiting'`; on confirm, call `api.cancelJob(job.id)`, surface errors through the existing `ErrorNote`/`setError` path.
- Verify: `npm --prefix ui test -- JobView`
- Success: test passes.

### Task 9: `cancelled` badge tone in the jobs list
- Files: modify `ui/src/App.tsx`; extend existing App test coverage of `JOB_TONE`/the jobs table if one exists, else add a focused test in `ui/src/App.test.tsx`
- RED: test asserting a job row with `state.state === 'cancelled'` renders a `muted` badge instead of falling through to the `?? 'muted'` default silently (i.e. lock the explicit mapping, not just the fallback).
- GREEN: add `cancelled: 'muted'` to `JOB_TONE`.
- Verify: `npm --prefix ui test -- App.test`
- Success: test passes.

### Task 10: collapsible `Card`
- Files: modify `ui/src/ui/Card.tsx`; extend `ui/src/ui/ui.test.tsx`
- RED: add tests: (a) `<Card collapsible storageKey="x" title="T">` renders a chevron toggle button with `aria-expanded="true"` and visible body; (b) clicking it sets `aria-expanded="false"` and hides the body (e.g. body wrapper gets `hidden` or is unmounted — pick one and assert it); (c) a second mount with the same `storageKey` after the first was collapsed starts collapsed (simulate via `localStorage.setItem('card-collapsed:x', '1')` before render, or by actually toggling then unmounting/remounting in the test). Fails: no `collapsible`/`storageKey` props, no chevron button.
- GREEN: extend `CardProps` with optional `collapsible?: boolean` and `storageKey?: string`; when `collapsible` is true, read initial state from `localStorage.getItem(\`card-collapsed:${storageKey}\`) === '1'`, render a chevron `<button aria-expanded={!collapsed} aria-label={collapsed ? 'Expand' : 'Minimize'}>` in `ui-card-head` (alongside `actions`), toggling state and writing `localStorage.setItem(...)` (wrapped in try/catch like `SIDEBAR_KEY` in `App.tsx`). When collapsed, don't render `ui-card-body`'s children (conditionally render the body div).
- Verify: `npm --prefix ui test -- ui.test`
- Success: tests pass.

### Task 11: roll out `collapsible` to call sites — Inventory, Fleet, Vms, Dev
- Files: modify `ui/src/pages/Inventory.tsx`, `ui/src/pages/Fleet.tsx`, `ui/src/pages/Vms.tsx`, `ui/src/pages/Dev.tsx`
- RED: for one representative page (e.g. `Inventory.test.tsx`), add an assertion that its `Card` renders with a minimize button (role `button`, name matching `/minimize/i`). Fails: `collapsible` not passed yet.
- GREEN: add `collapsible storageKey="<page>-<card-purpose>"` (stable, descriptive key, e.g. `"inventory-hosts"`, `"fleet-boxes"`, `"vms-list"`, `"dev-installs"`) to each `<Card>` in these four files.
- Verify: `npm --prefix ui test -- Inventory Fleet Vms Dev`
- Success: existing tests still pass; new assertion passes.

### Task 12: roll out `collapsible` to call sites — Marketplace, Plugins, Import, Activity, Backlog, JobView
- Files: modify `ui/src/pages/Marketplace.tsx`, `ui/src/pages/Plugins.tsx`, `ui/src/pages/Import.tsx`, `ui/src/pages/Activity.tsx`, `ui/src/pages/Backlog.tsx`, `ui/src/pages/JobView.tsx`
- RED: same pattern as Task 11 for one representative page in this group (e.g. `Marketplace.test.tsx`).
- GREEN: add `collapsible storageKey="<page>-<card-purpose>"` to every remaining `<Card>` instance across these six files (per the ~16-instance inventory in the spec).
- Verify: `npm --prefix ui test`
- Success: full frontend suite passes.

### Task 13: `gear` icon
- Files: modify `ui/src/Icons.tsx`
- RED: test in `ui/src/Icons.tsx`'s existing test file (or `ui.test.tsx` if icons aren't separately tested — check first) asserting `<Icon name="gear" />` renders an `<svg>`. If icons have no dedicated test file today, skip RED/GREEN split and instead make this task's "verify" the TypeScript compiler catching a missing `IconName` member where Task 14 uses `name="gear"` — note that explicitly rather than inventing a test file that doesn't match the codebase's pattern.
- GREEN: add a `gear` entry to `ICONS` (simple cog/gear glyph, 24px grid, matching the existing stroke style) and ensure `IconName` (`keyof typeof ICONS`) picks it up automatically.
- Verify: `npm --prefix ui run build`
- Success: no type errors; `gear` is a valid `IconName`.

### Task 14: `SettingsModal` component
- Files: create `ui/src/SettingsModal.tsx`, test `ui/src/SettingsModal.test.tsx`
- RED: render `<SettingsModal onClose={fn} mode="system" setMode={fn} accent="..." setAccent={fn} version={...} checkingUpdate={false} onCheckUpdate={fn} update={null} />`-shaped props (mirror whatever minimal prop set is needed); assert it renders inside a `Dialog` with the theme segmented control, accent swatches, version text, and a "Check for updates" button that calls `onCheckUpdate` on click. Fails: component doesn't exist.
- GREEN: create `SettingsModal` using the existing `Dialog` component, moving the JSX currently at `App.tsx:496-526` (appearance block) and `App.tsx:527-540` (version + update button) into it, parameterized via props rather than closing over `App`'s internals.
- Verify: `npm --prefix ui test -- SettingsModal`
- Success: test passes.

### Task 15: wire the gear button into `App.tsx`, trim the sidebar footer
- Files: modify `ui/src/App.tsx`; update `ui/src/App.test.tsx` (and `App.a11y.test.tsx`/`App.axe.test.tsx` if they assert on the sidebar footer's current contents — check first and adjust rather than skip)
- RED: add/adjust an `App.test.tsx` test asserting: a gear button exists in `.app-titlebar`; clicking it opens the Settings modal (theme controls visible there); the sidebar `#app-more` block no longer renders the appearance segmented control or the "Check for updates" button directly (only Sign out + Install app). Fails against current markup.
- GREEN: add a gear `<button>` to the `app-titlebar` header (next to `palette-trigger`) that opens `settingsOpen` state; render `{settingsOpen && <SettingsModal ... onClose={() => setSettingsOpen(false)} />}`; remove the `.appearance` block and the "Check for updates" `<Button>` + version `<p>` from the `#app-more` footer, keeping `InstallApp` and the Sign out button there. Command palette's `theme-*`/`accent-*`/`updates` actions keep calling the same `theme.setMode`/`theme.setAccent`/`checkForUpdates` handlers — no change needed there since they don't reference the removed markup.
- Verify: `npm --prefix ui test -- App`
- Success: all App-related tests pass.

### Task 16: full-suite sanity pass
- Files: none (verification only)
- RED: n/a
- GREEN: n/a
- Verify: `cargo test -p remotease-jobs -p remotease-web && npm --prefix ui run build && npm --prefix ui test`
- Success: everything green — backend tests, frontend typecheck+build, full frontend test suite.

## Approval
- [x] Approved by user

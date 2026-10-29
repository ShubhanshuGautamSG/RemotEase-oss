# Recipe Step-Progress Modal Implementation Plan

**Goal:** Any recipe-driven button (GH-runner setup/remove, VPS harden) opens a reusable modal showing live per-step status with a plain-language description of what's happening, reattaches to the same in-progress/failed run if closed and reopened, and offers a one-click Retry on failure.
**Architecture:** A new `StepStatus`/`JobRun::step()` surface (registry crate) lets every recipe job report structured per-step state, durably persisted on a new `jobs.steps_json` column and streamed as a new `JobEvent::Step` WS frame (the existing generic `event_json` serializer picks it up with zero `ws.rs` changes, since `JobEvent` already derives a tagged `Serialize`). The three existing per-handler check/run/verify loops (`harden.rs`, `gh_runner_setup.rs`, `gh_runner_remove.rs`) collapse into one shared executor in `remotease-recipes` — the single call site for `job.step(...)`, so every current and future recipe job gets this for free. `util.gh_runner.{setup,remove}` gain the same `dry_run` input `vps.harden` already has (same mechanism: submits its own tiny, non-gated job whose result is the rendered step preview — not a separate job-less code path). Frontend: a `useJobStream` hook extracted from `JobView.tsx`, and a new `<RecipeRunModal>` that uses `localStorage` to reattach to a tracked job id per caller-chosen key.
**Tech stack:** Rust (`remotease-registry`, `remotease-jobs`, `remotease-recipes`, `remotease-app-vps`, `remotease-app-utilities`, `remotease-web`), React/TypeScript (`ui/src/ui/`, `ui/src/pages/{Fleet,Inventory,JobView}.tsx`), sqlx migration, Vitest, cargo test.
**Spec:** `docs/superpowers/specs/2026-10-26-recipe-step-progress-modal-design.md`
**Global constraints:**
- `vps.harden`'s existing tests (dry-run shape, real-run approval gate, sudo path) must pass with unchanged assertions after the shared-executor extraction — behavior-preserving refactor proven before new capability work builds on it.
- No handler may call `job.step(...)` directly outside the shared executor — the whole point is one call site, not three to keep in sync.
- `StepStatus` is decided by the executor from the step's own `check`/`run`/`verify` outcomes, never guessed by the frontend from log text.
- This plan continues in the `vm-onboarding-gh-runner` worktree's lineage (a new branch off it) since it depends on `util.gh_runner.*`, which isn't on `main` yet.

---

## Tasks

### Task 1 — `StepStatus` + `JobRun::step()` (registry crate)

**Files:** `crates/remotease-registry/src/capability.rs`

Add, near the existing `JobState`-adjacent types (or directly above `JobRun`):
```rust
/// The outcome of one recipe step, reported via [`JobRun::step`]. Decided
/// by the shared recipe executor from the step's own `check`/`run`/
/// `verify` results — never inferred from log text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    /// The step's `run` is executing (or about to).
    Running,
    /// The step's `check` probe already reported success — `run` was
    /// never executed.
    Skipped,
    Done,
    Failed,
}
```
Add to the `JobRun` trait (next to `checkpoint`/`log`):
```rust
/// Record one recipe step's structured status — durable and streamed,
/// independent of `checkpoint`'s approval-gate role. Every call for a
/// given `name` overwrites that step's prior status (e.g. `Running` then
/// `Done`).
async fn step(&self, name: &str, status: StepStatus) -> Result<(), CapabilityError>;
```
Check whether `Capability`/`CapabilityError` already import `Serialize`/
`Deserialize` in this file (they likely do, for other wire types) — add the
import only if missing. Export `StepStatus` from `remotease-registry::lib.rs`
alongside the existing `JobRun`/`CapabilityError` etc. re-exports.

This is a trait addition — every existing `impl JobRun` (today only
`JobRunCtx` in `remotease-jobs`) will fail to compile until Task 3 adds the
impl. That's expected; Tasks 1–3 land together before anything else in this
plan can compile.

**Verify:** `cargo build -p remotease-registry` compiles (the trait alone,
no implementors yet, compiles fine — Rust doesn't require every trait to
have an impl in the same crate). `cargo build --workspace` will FAIL until
Task 3 — that's fine, note it in your report, don't try to make the whole
workspace compile in this task alone.

**Report:** `.superpowers/sdd/task-01-report.md`.

---

### Task 2 — `jobs.steps_json` migration + `JobStore`/`JobRecord` additions

**Files:** `crates/remotease-inventory/migrations/0014_job_steps.sql` (new),
`crates/remotease-jobs/src/store.rs`

**Migration** (mirror `0002_jobs_input_hash.sql`'s one-liner style):
```sql
-- jobs.steps_json holds the structured per-step status array
-- (JobRun::step), the durable half of the live `step` WS event — same
-- read-after-restart guarantee the `checkpoint` column already has.
ALTER TABLE jobs ADD COLUMN steps_json TEXT;
```

**`store.rs` additions:**
```rust
/// One recipe step's structured status, as stored in `jobs.steps_json`
/// and reported over the wire. Mirrors [`remotease_registry::StepStatus`]
/// — kept as a local type (not a re-export) since this crate must not
/// depend on `remotease-registry` for its own storage shape... 
```
STOP — check first whether `remotease-jobs` already depends on
`remotease-registry` (it certainly does, for `JobMeta`/`Actor` per the
existing `use remotease_registry::{Actor, JobMeta};` import at the top of
this file). If it does (it does), do NOT duplicate `StepStatus` — import
and reuse `remotease_registry::StepStatus` directly, and define only:
```rust
use remotease_registry::StepStatus;

/// One step's current status, as persisted in `jobs.steps_json` — an
/// ordered array reflecting the order steps were first reported.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepState {
    pub name: String,
    pub status: StepStatus,
}
```
Add `pub steps: Vec<StepState>` to `JobRecord`, parsed in `record_from_row`:
```rust
let steps_json: Option<String> = row.get("steps_json");
let steps = steps_json
    .and_then(|s| serde_json::from_str::<Vec<StepState>>(&s).ok())
    .unwrap_or_default();
```
(include `steps` in the struct literal `record_from_row` builds, and add
`steps_json` to every `SELECT` column list this file already names
explicitly for `get`/`list` — check both query strings, they currently
enumerate columns rather than using `SELECT *`.)

Add a store method mirroring `set_checkpoint`'s shape exactly:
```rust
/// Upsert one step's status into the row's `steps_json` array — read,
/// update-or-append the named entry, write back. Steps per job are O(5–10)
/// and this isn't a hot path, so a read-modify-write is the right amount
/// of machinery (no separate table).
pub async fn set_step(&self, id: JobId, name: &str, status: StepStatus) -> Result<(), JobError> {
    let row = sqlx::query("SELECT steps_json FROM jobs WHERE id = ?")
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(JobError::NotFound(id.0))?;
    let existing: Option<String> = row.get("steps_json");
    let mut steps: Vec<StepState> = existing
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if let Some(entry) = steps.iter_mut().find(|s| s.name == name) {
        entry.status = status;
    } else {
        steps.push(StepState { name: name.to_string(), status });
    }
    let encoded = serde_json::to_string(&steps)
        .map_err(|e| JobError::Corrupt(format!("encoding steps_json: {e}")))?;
    sqlx::query("UPDATE jobs SET steps_json = ?, updated_at = ? WHERE id = ?")
        .bind(encoded)
        .bind(now_unix())
        .bind(id.0)
        .execute(&self.pool)
        .await?;
    Ok(())
}
```
Export `StepState` from `remotease-jobs::lib.rs` alongside the existing
`JobRecord`/`JobState`/`JobId` re-exports.

**Verify:** `cargo build -p remotease-jobs` — will still fail until Task 3
wires the `JobRun` impl, but confirm `cargo build -p remotease-inventory`
(the migration compiles/runs) and `cargo build -p remotease-jobs --lib`
gets as far as the `store.rs` module compiling in isolation (you can check
this with `cargo check -p remotease-jobs` and read the error list — it
should only complain about `runner.rs`'s `JobRun` impl being incomplete,
not about anything in `store.rs`).

**Report:** `.superpowers/sdd/task-02-report.md`.

---

### Task 3 — `JobEvent::Step` + `JobRunCtx::step()` impl (runner.rs)

**Files:** `crates/remotease-jobs/src/runner.rs`

Add a variant to the existing tagged enum:
```rust
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JobEvent {
    Log { line: String },
    State { state: JobState },
    Step { name: String, status: StepStatus },
}
```
(`StepStatus` import: `use remotease_registry::StepStatus;` — confirm this
module already has a `use remotease_registry::{...}` import line to extend
rather than adding a second one.)

Implement the trait method on `JobRunCtx`, mirroring `checkpoint`'s
non-gated branch (`step` never interacts with the approval gate — that
stays exclusively `checkpoint`'s job):
```rust
async fn step(&self, name: &str, status: StepStatus) -> Result<(), CapabilityError> {
    self.inner
        .store
        .set_step(self.id, name, status)
        .await
        .map_err(|e| CapabilityError::Internal(e.to_string()))?;
    self.inner.emit(
        self.id,
        JobEvent::Step { name: name.to_string(), status },
    );
    Ok(())
}
```
Place it in the `impl JobRun for JobRunCtx` block alongside `checkpoint`/
`log`/`gate_passed`.

No change needed to `crates/remotease-web/src/ws.rs`'s `event_json` — it
already does `serde_json::to_value(ev)` generically over the whole
`JobEvent` enum, so the new `Step` variant serializes to
`{"kind":"step","name":...,"status":...}` automatically. Confirm this by
reading `event_json`'s body before assuming it — if it has grown a
per-variant match arm since this plan was written, handle that instead.

**Verify:** `cargo build --workspace` now compiles end to end (Tasks 1–3
together complete the trait/impl pair). `cargo test -p remotease-jobs`
passes unchanged (no existing test exercises `step()` yet — that comes
with the handlers in later tasks).

**Report:** `.superpowers/sdd/task-03-report.md`.

---

### Task 4 — shared recipe-step executor in `remotease-recipes`

**Files:** `crates/remotease-recipes/src/lib.rs`, `crates/remotease-recipes/tests/recipe.rs`

Read `crates/apps/remotease-app-vps/src/harden.rs`'s `run_recipe`/`exec_step`
methods in full before writing this — they are the ground truth for the
check→run→verify→checkpoint→log sequencing this task must preserve exactly
(including: `check` success → log "already applied" and skip; `run`
failure → clipped-stderr error; `verify` failure → its own clipped error;
`job.checkpoint(&step.name)` BEFORE the step body, not after).

Add to `remotease-recipes`:
```rust
use remotease_registry::{CapabilityError, JobRun, StepStatus};

/// Run every step of `exec_steps`/`log_steps` (same-length, same-order
/// pairs from [`Recipe::render_for_exec`]/[`Recipe::render_for_log`])
/// against `exec`, checkpointing and reporting structured step status as
/// it goes. `exec` is injected so callers keep their own vps-id-scoping
/// and (for `vps.harden`) sudo-wrapping — this function only owns the
/// check/run/verify/checkpoint/log/step sequencing, which was previously
/// duplicated across `vps.harden`, `util.gh_runner.setup`, and
/// `util.gh_runner.remove`.
///
/// Returns the names of every step that actually ran (not `Skipped`), in
/// order — callers that need that list (today, none do beyond logging)
/// can use it; nothing is lost relative to the three duplicated versions.
pub async fn run_recipe_steps<F, Fut>(
    exec_steps: &[RenderedStep],
    log_steps: &[RenderedStep],
    job: &dyn JobRun,
    exec: F,
) -> Result<Vec<String>, CapabilityError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, CapabilityError>>,
{
    let mut ran = Vec::new();
    for (exec_step, log_step) in exec_steps.iter().zip(log_steps.iter()) {
        job.checkpoint(&exec_step.name).await?;
        if let Some(check) = &exec_step.check {
            let out = exec(check.clone()).await?;
            if out["exit_code"].as_i64() == Some(0) {
                job.log(&format!("{}: already applied", log_step.name)).await?;
                job.step(&exec_step.name, StepStatus::Skipped).await?;
                continue;
            }
        }
        job.step(&exec_step.name, StepStatus::Running).await?;
        if !log_step.run.is_empty() {
            job.log(&format!("{}: {}", log_step.name, log_step.run)).await?;
        }
        let out = exec(exec_step.run.clone()).await?;
        if out["exit_code"].as_i64() != Some(0) {
            job.step(&exec_step.name, StepStatus::Failed).await?;
            return Err(CapabilityError::Internal(format!(
                "step {} failed (exit {}): {}",
                log_step.name,
                out["exit_code"],
                clip(out["stderr"].as_str().unwrap_or(""))
            )));
        }
        if let Some(verify) = &exec_step.verify {
            let out = exec(verify.clone()).await?;
            if out["exit_code"].as_i64() != Some(0) {
                job.step(&exec_step.name, StepStatus::Failed).await?;
                return Err(CapabilityError::Internal(format!(
                    "step {} failed verification (exit {}): {}",
                    log_step.name,
                    out["exit_code"],
                    clip(out["stderr"].as_str().unwrap_or(""))
                )));
            }
        }
        job.step(&exec_step.name, StepStatus::Done).await?;
        job.log(&format!("{}: ok", log_step.name)).await?;
        ran.push(exec_step.name.clone());
    }
    Ok(ran)
}

/// Bounded stderr for failure messages, moved here from
/// `remotease-app-vps::core`/`remotease-app-utilities`'s copies (both of
/// which duplicated it) — the one copy the shared executor itself needs.
pub fn clip(s: &str) -> String {
    let trimmed = s.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let start = chars.len().saturating_sub(256);
    chars[start..].iter().collect()
}
```
Add `remotease-registry = { path = "../remotease-registry" }` to
`remotease-recipes`'s `Cargo.toml` `[dependencies]`.

Port the existing `clip` unit test (from `remotease-app-vps::core`'s
`#[cfg(test)] mod clip_tests`) into this crate's test module verbatim —
it's moving, not duplicating; delete the original once ported (handled in
this task, since `clip` moves here).

**Do not** touch `harden.rs`/`gh_runner_setup.rs`/`gh_runner_remove.rs` in
this task — this task only builds and unit-tests the shared function in
isolation. Add a focused test in `remotease-recipes/tests/recipe.rs`:
```rust
// A minimal fake JobRun recording checkpoint/log/step calls, and a fake
// exec() keyed by command string, prove run_recipe_steps's sequencing:
// check-hit skips with Skipped, a run failure reports Failed and stops,
// everything else reports Running then Done in order.
```
(Write the fake `JobRun` impl and the two tests — happy path all-steps-run,
and a failing-step-stops-the-loop case — using `#[async_trait]` the same
way other test doubles in this codebase do; check an existing test's fake
trait-impl pattern, e.g. anything in `remotease-registry`'s own tests, for
the house style before inventing one.)

**Verify:** `cargo test -p remotease-recipes` — new tests pass.
`cargo build --workspace` still clean (nothing calls the new function yet).

**Report:** `.superpowers/sdd/task-04-report.md`.

---

### Task 5 — migrate `vps.harden` onto the shared executor

**Files:** `crates/apps/remotease-app-vps/src/harden.rs`, `crates/apps/remotease-app-vps/src/core.rs`

Behavior-preserving refactor — the regression guard is
`crates/apps/remotease-app-vps/tests/harden.rs` passing with **unchanged
assertions**.

Replace `HardenJob::run_recipe`'s manual loop (the `for step in &rendered
{ job.checkpoint...; if step.name == core::VERIFY_STEP {...} else {
self.exec_step(...) } }` block) with a call to
`remotease_recipes::run_recipe_steps`. The one wrinkle: `VERIFY_STEP`
(`"verify_new_login"`) is NOT a normal exec step — it's a job-level step
whose "run" is empty and whose real logic is `verify_new_login`'s
credential-flip dance, not an `ssh.exec` call. `run_recipe_steps`'s
generic `exec` closure can't express that special case.

Resolve this by keeping `verify_new_login` OUTSIDE the shared loop exactly
as it is today: split the recipe's rendered steps into two slices — before
the verify step, and from the verify step onward — and call
`run_recipe_steps` TWICE: once for the steps before `VERIFY_STEP`, then run
`verify_new_login` directly (unchanged, still calling `job.checkpoint`
itself as it does today — confirm whether it needs to also call
`job.step(VERIFY_STEP, ...)` for UI parity; if it does, add exactly those
two calls — `Running` before, `Done`/`Failed` after — directly in
`verify_new_login`, mirroring what the shared loop would have done), then
call `run_recipe_steps` again for the remaining steps (`lockout` onward).

Write the exact split point using `core::VERIFY_STEP`'s position in
`rendered` (find its index once via `.iter().position(...)`).

`exec_step`'s old body is now dead code (replaced by the shared executor)
— delete it. `clip` moves to `remotease-recipes` in Task 4; update this
crate's `use` to `remotease_recipes::clip` and delete the local copy +
its test module (ported in Task 4 — confirm it's actually there before
deleting here, don't delete and then discover it wasn't ported).

**Verify:** `cargo test -p remotease-app-vps` — every pre-existing test in
`tests/harden.rs` passes with unchanged assertions (sandbox-disabled,
localhost bind — see prior tasks' notes on this). `cargo clippy -p
remotease-app-vps` clean.

**Report:** `.superpowers/sdd/task-05-report.md`.

---

### Task 6 — migrate `util.gh_runner.setup`/`remove` onto the shared executor

**Files:** `crates/apps/remotease-app-utilities/src/gh_runner_setup.rs`,
`crates/apps/remotease-app-utilities/src/gh_runner_remove.rs`

Simpler than Task 5 — neither handler has a `verify_new_login`-style
special step; every step is a plain exec. Replace each handler's manual
loop with one call to `remotease_recipes::run_recipe_steps`, passing an
`exec` closure that captures `ctx`/`self.vps_id` and calls
`ssh.exec` exactly as the old inline loop did. Delete each file's now-dead
`exec_step` method. `remotease-app-utilities`'s `Cargo.toml` already
depends on `remotease-recipes`; if either file still imports
`remotease_app_vps::core::clip` directly, repoint to
`remotease_recipes::clip` (moved in Task 4) and drop the
`remotease-app-vps` dependency from `Cargo.toml` if nothing else in this
crate still needs it (check first — `cargo tree`/grep before removing).

**Verify:** `cargo test -p remotease-app-utilities` (sandbox-disabled) —
every pre-existing test in `tests/setup.rs` and `tests/remove.rs` passes
with unchanged assertions (this proves the refactor preserved exec order
and error text byte-for-byte, since those tests assert on
`executed_commands()` content). `cargo clippy -p remotease-app-utilities`
clean.

**Report:** `.superpowers/sdd/task-06-report.md`.

---

### Task 7 — `dry_run` for `util.gh_runner.setup`/`remove`

**Files:** `crates/apps/remotease-app-utilities/src/core.rs`,
`crates/apps/remotease-app-utilities/src/gh_runner_setup.rs`,
`crates/apps/remotease-app-utilities/src/gh_runner_remove.rs`,
`crates/apps/remotease-app-utilities/tests/{setup,remove}.rs`

Read `crates/apps/remotease-app-vps/src/harden.rs`'s dry-run branch (the
`if self.dry_run { let vars = Vars {...}; let steps = self.recipe.
render_for_log(&vars); return Ok(json!({"dry_run":true, "recipe":...,
"steps": core::steps_json(&steps)})); }` block, and `core::steps_json`'s
`RenderedStep -> Value` mapping) as the exact shape to reproduce. Also read
`core::DRY_RUN_PUBKEY`'s definition — the placeholder-value precedent this
task mirrors for the vars a real dry run can't otherwise resolve without
touching the box.

1. `core.rs`: add `dry_run: bool` to both `SetupInput`/`RemoveInput`
   (defaulted `false` when absent, same style as `labels`'s `unwrap_or`
   default), and a `steps_json`-equivalent helper if one doesn't already
   exist generically (check whether `remotease_recipes::RenderedStep` has
   a `Serialize` derive already — if so, `serde_json::to_value(&steps)`
   may already produce the right shape without a bespoke mapper; only
   write a custom `steps_json`-style function if the derived JSON shape
   doesn't match `{name, check, run, verify, destructive}` as
   `vps.harden`'s `core::steps_json` produces it).
2. `core.rs`: add a placeholder arch tuple for setup's preview, mirroring
   `DRY_RUN_PUBKEY`'s naming:
   ```rust
   /// Placeholder values for a dry run — never touches the box to resolve
   /// a real arch, same precedent as vps.harden's DRY_RUN_PUBKEY.
   pub const DRY_RUN_ARCH: &str = "x86_64";
   ```
3. `gh_runner_setup.rs`: in `SetupJob::run`, add an early branch BEFORE the
   real `uname -m` exec: if `self.dry_run`, resolve `release =
   core::runner_release(core::DRY_RUN_ARCH)` instead of execing, render via
   `render_for_log` (never `render_for_exec` — a dry run must not know or
   need the real token at all; pass a placeholder like `"<token>"` only if
   the recipe's redaction already hides it anyway — simplest is to call
   `render_for_log(&vars)` exactly as harden's dry run does, since
   `render_for_log` already redacts `secret_vars` regardless of what's
   passed), and return `Ok(json!({"dry_run": true, "recipe":
   self.recipe.name, "version": self.recipe.version, "checksum":
   self.recipe.checksum, "steps": <rendered-steps-as-json>}))` without
   calling `ssh.exec` or `ctx.inventory.kv(...).set(...)` at all.
4. `SetupCapability::call`: when `parsed.dry_run`, submit the job with
   `requires_approval: false` (same as harden's `!parsed.dry_run`) instead
   of always `true`.
5. `gh_runner_remove.rs`: same shape — `RemoveJob::run`'s dry-run branch
   needs no placeholder beyond the token (it already has the real
   `GhRunnerRecord` looked up by `RemoveCapability::call` before
   submitting, read-only, no box touch), so render via `render_for_log`
   using the real `work_dir`/`runner_name`/`user` and return the same
   `{dry_run, recipe, version, checksum, steps}` shape. `RemoveCapability::
   call`: `requires_approval: !parsed.dry_run`.
6. Update both capabilities' `schema()` input to add
   `"dry_run": {"type": "boolean", "description": "Preview the steps without executing anything."}`.

Add tests to `tests/setup.rs`/`tests/remove.rs`:
```rust
#[tokio::test]
async fn setup_dry_run_previews_steps_without_touching_the_box() {
    let h = harness().await;
    let out = invoke(&h, json!({
        "vps_id": h.vps_id, "repo_url": "https://github.com/acme/widgets",
        "token": "ghs_x", "dry_run": true
    })).await; // still returns {job_id} — dry_run is still a (trivial) job
    let state = wait_for(&h.jobs, out, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    let result = h.jobs.result(out).await.unwrap().unwrap();
    assert_eq!(result["dry_run"], json!(true));
    assert!(result["steps"].as_array().unwrap().iter().any(|s| s["name"] == "configure"));
    assert!(h.server.executed_commands().is_empty(), "dry run must not exec anything");
}
```
(Mirror the exact helper names — `invoke`/`wait_for`/`harness` — already in
each test file; adjust the assertion to each file's real return-type
convention, e.g. if `invoke` already unwraps to a `JobId` directly rather
than a raw `Value`.) Add an equivalent for `remove`.

**Verify:** `cargo test -p remotease-app-utilities` (sandbox-disabled) —
new dry-run tests pass, all pre-existing tests still pass. `cargo clippy`
clean.

**Report:** `.superpowers/sdd/task-07-report.md`.

---

### Task 8 — web layer: `JobView` wire struct gains `steps`

**Files:** `crates/remotease-web/src/routes.rs`

Add `pub steps: Vec<remotease_jobs::StepState>` to the `JobView` struct
(the one at line ~441, wrapping `JobRecord` for the wire — not to be
confused with the frontend's identically-named `JobView` React component)
and to its `From<JobRecord>` impl's struct literal (`steps: r.steps`).
Confirm `remotease_jobs::StepState` derives `Serialize` (it does, from Task
2) so this needs no further annotation. Check whether `GET /api/jobs/{id}`
(`api.getJob` on the frontend) and the WS snapshot both go through this
same `JobView::from` conversion (grep for other `JobView::from`/`JobView
{` construction sites in `routes.rs`/`ws.rs`) — if there's more than one,
every site picks up `steps` automatically since it's the same struct;
confirm there isn't a second, separately-maintained wire shape somewhere
that also needs the field added by hand.

**Verify:** `cargo build -p remotease-web` clean. If `remotease-web` has
existing tests asserting on the full JSON shape of a job snapshot/get
response, run them and confirm they still pass (an added field is additive,
should not break strict-shape assertions unless one explicitly checks for
an exact key set — fix only if you find one, don't go looking for trouble).

**Report:** `.superpowers/sdd/task-08-report.md`.

---

### Task 9 — frontend: `useJobStream` hook extraction

**Files:** `ui/src/hooks/useJobStream.ts` (new), `ui/src/pages/JobView.tsx`,
`ui/src/api.ts`

Pure refactor — read all of `JobView.tsx`'s current `useEffect` (the WS
subscribe/backlog-merge/overlap-dedup logic, lines ~44–153 as read during
spec research) before touching anything. Extract it into:
```ts
// ui/src/hooks/useJobStream.ts
export function useJobStream(jobId: number) {
  const [job, setJob] = useState<JobRow | null>(null)
  const [logs, setLogs] = useState<string[]>([])
  const [result, setResult] = useState<unknown>(null)
  const [error, setError] = useState<string | null>(null)
  // ...body is JobView.tsx's existing useEffect, verbatim, generalized
  // from the closed-over `jobId` to the hook's parameter (no behavior
  // change — same socket mint, same backlog merge, same MAX_LOG_LINES cap).
  return { job, logs, result, error, setError }
}
```
`job.steps` comes along for free once Task 8 lands, since `job` is already
the full `JobRow` the snapshot/state frames carry — no new field needed in
the hook itself, just thread the backend's new `steps` array through the
existing `JobRow`/`JobEventFrame` types (next sub-step).

In `ui/src/api.ts`: add `steps: StepState[]` to the `JobView` (frontend)
interface, and:
```ts
export type StepStatus = 'running' | 'skipped' | 'done' | 'failed'
export interface StepState { name: string; status: StepStatus }
```
Add a `| { kind: 'step'; name: string; status: StepStatus }` arm to the
existing `JobEventFrame` union. In the hook (or directly in `JobView.tsx`
before extraction, your choice of order), handle the new frame kind: on
`'step'`, merge into `job.steps` the same way `'state'` already merges into
`job.state` (`setJob((prev) => prev ? {...prev, steps: upsert(prev.steps, frame)} : prev)`
where `upsert` replaces-or-appends the named entry — write this as a small
local helper, not inline repeated logic).

Rewrite `JobView.tsx`'s component to call `useJobStream(jobId)` instead of
its own inline effect — delete the now-duplicated state/effect, keep
everything else (the approval banner, stop button, dry-run preview card,
log `<pre>`) unchanged.

**Verify:** `cd ui && npx tsc --noEmit` clean. `cd ui && npx vitest run
src/pages/JobView.test.tsx` — every pre-existing test passes unchanged (this
is the regression guard proving the extraction didn't change `JobView`'s
behavior). `cd ui && npx vitest run` full suite green.

**Report:** `.superpowers/sdd/task-09-report.md`.

---

### Task 10 — `<RecipeRunModal>` component

**Files:** `ui/src/ui/RecipeRunModal.tsx` (new), `ui/src/ui/RecipeRunModal.test.tsx` (new), `ui/src/ui/index.ts` (export it, if such a barrel file exists — check; this codebase's other `ui/` components may be exported individually without a barrel, match whatever convention `Dialog`/`Card` already use)

Props:
```ts
interface RecipeRunModalProps {
  open: boolean
  onClose: () => void
  /** Human label for the modal title, e.g. "Set up GH runner on web-1". */
  title: string
  /** localStorage key uniquely identifying the target, e.g.
   * `gh_runner_setup:${vpsId}:default`. */
  storageKey: string
  /** POST the real capability call (dry_run: false) → {job_id}. */
  submit: () => Promise<number>
  /** POST the capability call with dry_run: true → {job_id}; the modal
   * waits for that job to finish (it's near-instant) and reads its
   * `steps` from the result, purely to seed the initial "pending" rows
   * before a real job exists. */
  preview: () => Promise<number>
}
```
Behavior:
1. On `open` becoming true: read `localStorage.getItem(storageKey)`. If
   present and parses as a number, treat it as the tracked job id — do
   NOT call `preview()` or `submit()`; just attach via `useJobStream`.
2. Otherwise: call `preview()`, poll `api.getJob`/the stream until that
   preview job reaches `done` (it's non-gated and executes nothing, so
   this should resolve in well under a second — use the same `useJobStream`
   hook on the preview's job id briefly, or a simple `api.jobResult` poll
   with a short interval; pick whichever is less code, this is a short-lived
   internal detail, not user-facing state), read its `result.steps` to seed
   an initial step list, THEN call `submit()`, write the returned job id to
   `localStorage.setItem(storageKey, String(id))`, and attach to IT via
   `useJobStream` for the rest of the modal's life.
3. Render: title, then one row per step — merge the preview's static step
   list (names + redacted `run` text, for steps not yet in the live job's
   `steps` array) with the live job's `steps` array (overrides status once
   a step has actually started) — a step present in the live array wins;
   a step only in the preview list renders as implicitly "pending". Status
   badge per row: pending (muted), running (spinner/ok-tone), skipped
   (muted, labelled "already applied"), done (ok), failed (err).
4. When the attached job's `state.state === 'awaiting'`: render the same
   approval banner/Approve button `JobView.tsx` has (reuse `approveJob`
   from `../passkeys`, same call pattern).
5. When `state.state === 'failed'`: render a **Retry** button that does
   `localStorage.removeItem(storageKey)` then re-runs step 2's submit flow
   (a fresh `submit()` call) — the idempotent `check:` steps make the new
   job's already-done steps report `skipped` instantly.
6. A footer link "View full log →" that calls `onClose()` then whatever the
   caller's own job-opening navigation is (don't hardcode navigation inside
   this generic component — accept it as an optional
   `onViewFullLog?: (jobId: number) => void` prop instead, wired by each
   page to its own `onOpenJob`).
7. `onClose` only hides the modal (sets nothing in localStorage) — the
   tracked job id persists, so the next `open` reattaches to the same job
   regardless of its state (including `done`).

Tests (mirror whatever mocking convention `Fleet.test.tsx ` uses — a
stateful `vi.fn` fetch mock):
```tsx
it('seeds pending steps from preview, then shows live status as the real job progresses')
it('reattaches to a previously tracked job id from localStorage instead of submitting again')
it('shows an approval banner and approves through the existing passkey-aware flow')
it('retry clears the stored job id and resubmits after a failure')
```
Write these for real, matching this component's actual rendered text/roles
once built (don't guess ahead of the implementation — write the component
first, then tests asserting its real output).

**Verify:** `cd ui && npx tsc --noEmit` clean. `cd ui && npx vitest run
src/ui/RecipeRunModal.test.tsx` — all pass. Full suite still green.

**Report:** `.superpowers/sdd/task-10-report.md`.

---

### Task 11 — wire into `Fleet.tsx`

**Files:** `ui/src/pages/Fleet.tsx`, `ui/src/pages/Fleet.test.tsx`

Replace the GH-runner panel's direct `api.setupGhRunner`/`api.removeGhRunner`
+ `setJobId`/`setNotice` calls (added in the prior plan's Task 11) with
opening `<RecipeRunModal>`:
- "Set up GH runner" button now opens the modal instead of calling
  `setupGhRunner` immediately; the modal's `submit`/`preview` props wrap
  `api.invoke('util.gh_runner.setup', {...input, dry_run: false|true})`
  directly (or add thin `api.ts` wrappers mirroring `setupGhRunner`'s
  existing shape with a `dryRun` param — your call, keep it consistent with
  this file's existing style).
- `storageKey` = `` `gh_runner_setup:${selected}:default` ``.
- "Remove runner" keeps its existing confirm-dialog step (collecting the
  removal token) before opening the modal with `storageKey` =
  `` `gh_runner_remove:${selected}:default` `` and `submit` wrapping
  `util.gh_runner.remove`.
- `onViewFullLog` wired to the existing `onOpenJob` prop.

Update `Fleet.test.tsx`'s two GH-runner tests (from the prior plan's Task
11) to open the modal and assert step rows render, rather than asserting a
bare "job submitted" notice — read the component's actual new rendered
output once built before writing the exact assertions.

**Verify:** `cd ui && npx tsc --noEmit` clean. `cd ui && npx vitest run
src/pages/Fleet.test.tsx` — updated + pre-existing tests pass. Full suite
green.

**Report:** `.superpowers/sdd/task-11-report.md`.

---

### Task 12 — wire into `Inventory.tsx`

**Files:** `ui/src/pages/Inventory.tsx`, `ui/src/pages/Inventory.test.tsx`

"Harden" (real run) opens `<RecipeRunModal>`: `submit` wraps
`api.invoke('vps.harden', {vps_id, dry_run:false})`, `preview` wraps the
same call with `dry_run:true`, `storageKey` = `` `harden:${vps.id}` ``.

"Dry-run harden" stays exactly as it is today (a quick, complete,
non-interactive preview via the existing `onOpenJob` → `JobView` page path)
— per the spec, it is NOT rewired to the modal; the modal's own internal
`preview()` call already reuses the same `dry_run:true` mechanism
internally, so there's no duplicated capability logic, just two different
UI entry points to the same underlying call.

**Verify:** `cd ui && npx tsc --noEmit` clean. `cd ui && npx vitest run
src/pages/Inventory.test.tsx` — updated + pre-existing tests pass. Full
suite green.

**Report:** `.superpowers/sdd/task-12-report.md`.

---

### Task 13 — full backend regression pass

**Files:** none (verification only)

**Verify:**
```
cargo build --workspace
cargo test --workspace   # sandbox-disabled for the localhost-bind suites
cargo clippy --workspace --all-targets 2>&1 | grep -v "proc-macro-error2"
```
**Success:** zero new failures beyond the already-confirmed pre-existing
`backup_and_restore_through_the_cli`. `grep -rn "fn exec_step" crates/`
returns nothing (confirms all three duplicated loops are gone, replaced by
`run_recipe_steps`).

---

### Task 14 — full regression pass (backend + frontend) + whole-branch review

**Files:** none (verification only)

**Verify:**
```
cargo test --workspace
cd ui && npx tsc --noEmit && npx vitest run
```
**Success:** all green modulo the one known pre-existing Rust failure.
Manual end-to-end check (per the `verify` skill) — open a GH-runner setup
modal against a real onboarded VM, watch steps progress live, close and
reopen the modal mid-run to confirm reattachment, and trigger a failure
(e.g. a bad token) to confirm Retry resumes correctly — is recommended
before merging, since the automated suite's fake SSH backend can't
exercise the real WS round trip through a running `remotease-web` server.

- [x] Approved by user

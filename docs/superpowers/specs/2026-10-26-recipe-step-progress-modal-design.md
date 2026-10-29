# Recipe Step-Progress Modal Design

Date: 2026-10-26
Status: Approved
Branch: `recipe-step-progress-modal` (worktree off `vm-onboarding-gh-runner`, since this depends on `util.gh_runner.*`)

## 1. Intent

Every recipe-driven action in the UI (`vps.harden`'s Dry-run/Harden buttons
in `Inventory.tsx`, `util.gh_runner.setup`/`remove`'s buttons in
`Fleet.tsx`) submits a durable job and either shows a bare "job #N
submitted" notice with a link to the full Jobs page, or nothing at all.
There is no way to watch a recipe run step by step, see which step is
currently executing or which one failed, or re-open that view after
closing it. This milestone adds a reusable step-progress modal — click any
recipe button, see each step with a plain-language description of what's
happening to the target, live status per step, and (if you close the modal
and click the button again) the same in-progress or failed run, not a
fresh blank state.

## 2. Why a backend change

Today no job records *structured* per-step status — handlers only write
free-text log lines ("configure: ok", "step X failed..."). A modal that
parsed that text would silently break the moment a handler's wording
changed, and would need re-teaching for every new recipe job. So this adds
one small, durable, structured signal that every recipe job emits, and a
shared executor that emits it automatically so no handler has to remember
to call it correctly.

## 3. Backend changes

### 3.1 `JobRun::step` + `StepStatus`

`remotease-registry::capability` gains:
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus { Running, Skipped, Done, Failed }
```
and `JobRun` gains `async fn step(&self, name: &str, status: StepStatus) ->
Result<(), CapabilityError>;` alongside the existing `checkpoint`/`log`.

### 3.2 Shared recipe-step executor (dedup, not just a hook site)

`harden.rs`, `gh_runner_setup.rs`, and `gh_runner_remove.rs` each hand-roll
the same check→run→verify→checkpoint→log loop today. Extract it once into
`remotease-recipes` as a shared async function — this is the single call
site that invokes `job.step(...)`, so every current and future recipe job
gets structured status automatically, with no per-handler boilerplate.
Signature (exact shape finalized at implementation time, but the contract
is fixed): takes the rendered exec/log step pairs, a `job: &dyn JobRun`, and
an injected `exec: impl Fn(&str) -> Future<Output=Result<Value,
CapabilityError>>` closure (so sudo-wrapping and vps-id-scoping stay in each
caller, as they do today) — runs each step's `check` (→ `Skipped` on a
clean exit), else `step(Running)` → `run` → `verify` → `step(Done)` on
success or `step(Failed)` + the existing clipped-stderr error on failure.
Net effect: less code than today (one copy instead of three), not more.

### 3.3 Persistence: `jobs.steps_json`

New nullable `TEXT` column on the `jobs` table (same pattern as the
existing `checkpoint` column), migration added alongside the jobs table's
existing migration in `remotease-inventory`. `JobStore`'s `step()` upserts
the row's step array (read-modify-write: load, update-or-append the named
entry, write back — steps per job are O(5–10), this is not a hot path).
`JobRecord` gains `pub steps: Vec<StepState>` (`StepState { name: String,
status: StepStatus }`), parsed from the column, empty vec when null.

### 3.4 Live stream

`remotease-jobs::runner::JobEvent` gains `Step { name: String, status:
StepStatus }`, broadcast on the job's existing per-job channel. The web
layer's WS frame protocol gains a `"step"` frame kind mirroring it; the
`"snapshot"` frame's embedded job payload includes `steps`.

### 3.5 `dry_run` generalized to `util.gh_runner.{setup,remove}`

Both gain the same `dry_run?: boolean` input `vps.harden` already has:
when true, render the recipe via `render_for_log` using the same
placeholder-value precedent `vps.harden` already sets (its
`core::DRY_RUN_PUBKEY` constant for a value that would otherwise require a
real SSH call) — e.g. a placeholder arch tuple instead of actually running
`uname -m`. Returns the same shape `vps.harden`'s dry run already returns:
`{dry_run: true, recipe, version, checksum, steps}`. No job is submitted,
nothing touches the box. This is what lets the modal show the full step
list the instant it opens, before a real job exists.

## 4. Frontend changes

### 4.1 `useJobStream(jobId)` — shared hook

Extract `JobView.tsx`'s existing WS-subscribe/backlog-merge/overlap-dedup
logic (today ~80 lines inline in its `useEffect`) into a shared hook
returning `{ job, logs, steps, result, error }`. Both `JobView` and the new
modal use it — no duplicated socket plumbing, no behavior change to
`JobView` itself beyond the refactor.

### 4.2 `<RecipeRunModal>` — new, reusable, in `ui/src/ui/`

Props: `{ open: boolean; onClose: () => void; capability: string; storageKey:
string; preview: () => Promise<DryRunResult>; submit: () => Promise<number>
}`. `storageKey` is caller-chosen and must uniquely identify the target
(e.g. `` `gh_runner_setup:${vpsId}:default` `` or `` `harden:${vpsId}` ``).

Behavior on open:
1. Read `localStorage[storageKey]`. If it names a job id, fetch that job
   (`api.getJob`) and attach to its live stream via `useJobStream` —
   reopening after closing shows the same in-progress/failed/done run, not
   a fresh one.
2. Otherwise, call `preview()` to render the step list (all `pending`) so
   the user sees what's about to happen, then call `submit()`, store the
   returned job id under `storageKey`, and attach to its stream.

Rendering: one row per step — a status badge (pending/running/skipped/
done/failed) and the step's own rendered (redacted) command as the "what's
happening to the target" description (reusing the already-redacted
`render_for_log` text the preview/dry-run already produces — no new copy
to author per step). An approval banner + Approve button when the attached
job is `awaiting` (reuses `approveJob` from `passkeys.ts`, unchanged). A
single **Retry** button when `failed`: clears `localStorage[storageKey]`
and calls `submit()` again — thanks to every step's idempotent `check:`
probe, the fresh run's already-done steps become instant no-ops, so this
one button already behaves as "resume from the failure point" without any
new backend primitive. A link to the full `JobView` page for the raw log,
rather than re-implementing log tailing inside the modal.

Closing the modal never cancels the job (`onClose` only hides the UI); the
stored job id is what makes the next click on the same button reattach
instead of starting over.

### 4.3 Wiring (this pass only)

- `Fleet.tsx`'s GH-runner setup/remove buttons open the modal
  (`storageKey` per `vps_id`+runner name) instead of just setting a notice
  + `onOpenJob` link.
- `Inventory.tsx`'s "Dry-run harden"/"Harden" buttons open the modal
  (`storageKey` per `vps_id`) the same way. "Dry-run harden" specifically
  can just call `preview()` and never `submit()` at all — it already is a
  preview-only action today, so wiring it to the modal's preview-only path
  (no job submitted) is a direct fit, not a behavior change.

## 5. Out of scope

- Every other job-submitting button (`clis.*`, `dev.*`, `localvm.destroy`,
  `market.provision`) — `<RecipeRunModal>` is generic/reusable, so wiring
  it into a non-recipe job (one that has no step list at all) doesn't even
  apply; wiring it into a future recipe-based action is a small follow-up,
  not a redesign.
- A server-side "resume from a specific checkpoint" capability — the
  idempotent `check:`/`run:`/`verify:` step design this codebase already
  uses everywhere makes a plain resubmit correct today.
- Cross-device/cross-browser job tracking — `storageKey` lookup is
  `localStorage`-only; a different browser or a cleared cache simply shows
  "no run in progress" and starts fresh (acceptable: the job itself is
  still visible on the Jobs page regardless).
- Keeping a history of *past* attempts' step timelines in the modal — only
  the currently-tracked job id's steps are shown; prior attempts remain
  visible only via the Jobs list, unchanged from today.

## 6. Definitions of done

- `vps.harden`'s existing dry-run/real-run tests pass unchanged after the
  shared-executor extraction (behavior-preserving refactor, proven first).
- `util.gh_runner.setup`/`remove` gain a working `dry_run: true` path with
  the same `{dry_run, recipe, version, checksum, steps}` shape, no job
  submitted, nothing touches the box.
- A live job's `steps` array updates in real time over the WS stream and
  is durably readable via `jobs.get` after a process restart (same
  durability guarantee `checkpoint` already has).
- Clicking a recipe button, closing the modal mid-run, and clicking the
  same button again reattaches to the same job (visible via its current
  step/status), rather than submitting a second job.
- A failed run's Retry button resubmits and the resulting job's log shows
  already-completed steps reported `skipped` (via their `check:` probe),
  not re-executed.
- `Fleet.tsx` and `Inventory.tsx`'s recipe buttons open the modal; no other
  page's job-submitting buttons are touched in this pass.

- [x] Approved by user

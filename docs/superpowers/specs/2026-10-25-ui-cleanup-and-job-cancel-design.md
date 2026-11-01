# Spec: 2026-10-25-ui-cleanup-and-job-cancel

## Save as
- `docs/superpowers/specs/2026-10-25-ui-cleanup-and-job-cancel-design.md`
- Keep mockups, notes, and intermediate files in `.superpowers/brainstorm/` (gitignored).

## Scope
1. **Stop/cancel job button** (JobView.tsx)
   - New `Cancelled` variant on `JobState` (`crates/remotease-jobs/src/store.rs`), distinct from `Interrupted` so a manually-stopped job is never picked up by `resume_pending` on next app start.
   - New `Jobs::cancel(id)` method on the runner (`crates/remotease-jobs/src/runner.rs`): sets a cooperative cancel flag checked between job steps (log append / checkpoint boundaries); valid from `Queued`, `Running`, or `AwaitingApproval` states; transitions to `Cancelled` once the in-flight step (if any) returns, without aborting the in-flight network call itself.
   - New `POST /api/jobs/{id}/cancel` route (`crates/remotease-web/src/routes.rs`), mirroring `approve_job`.
   - New `api.cancelJob(id)` (`ui/src/api.ts`), mirroring `approveJob`.
   - New "Stop job" button in `ui/src/pages/JobView.tsx`, visible only while state is `Queued`/`Running`/`AwaitingApproval`, with a confirm step (reuses existing `Dialog` pattern) before firing — stopping a job is a one-way action.
   - `Cancelled` renders in the UI with its own neutral/distinct status styling (not reusing the `Failed` red style).

2. **Collapsible cards app-wide**
   - Extend the shared `ui/src/ui/Card.tsx` with an optional `collapsible` prop (default off, so call sites opt in rather than every card changing shape unexpectedly) and an internal minimize/expand chevron button in the top-right of the card header, next to any existing `actions`.
   - Collapsed state hides `ui-card-body`, keeps the header (title + actions + chevron) visible.
   - State persists per-card in `localStorage`, keyed by a required `storageKey` prop (explicit, not derived from title text, so renaming a title doesn't orphan state) — e.g. `card-collapsed:<storageKey>`.
   - Apply `collapsible` + a stable `storageKey` to the ~16 existing `<Card>` call sites across the 10 pages identified (Activity, Backlog, Dev, Fleet, Import, Inventory, JobView, Marketplace, Plugins, Vms).
   - Keyboard accessible (the chevron is a real `<button>` with `aria-expanded` and an `aria-label`), consistent with the existing a11y test suite (`App.a11y.test.tsx`, `App.axe.test.tsx`).

3. **Settings modal consolidation**
   - New gear-icon `IconButton` in the main app header (always visible), opening a `Dialog`-based Settings modal.
   - Modal contains: the existing appearance/theme segmented control + accent swatches (currently `App.tsx:496-526`), the check-for-updates button + version string + update result banner (currently `App.tsx:387-400, 527-540, 580-587`).
   - The sidebar "More" footer section keeps only Sign out + Install app; appearance and update-check controls are removed from it.
   - Command palette actions (`theme-${mode}`, `accent-${key}`, `updates`) keep calling the same handlers — behavior stays in sync whether triggered from the modal or the palette.

## Out of scope
- Hard/forceful job abortion (aborting an in-flight HTTP request to a cloud provider) — only cooperative cancel between steps.
- Retry-with-backoff for provisioning capacity errors (separate feature, not bundled here).
- Collapsing/expanding all cards at once (a "collapse all" bulk control) — per-card only.
- Any change to non-Card data displays that aren't already using the shared `Card` component.
- Removing the sidebar "More" section entirely — it stays, just slimmer.
- Changing which job states exist besides adding `Cancelled` (no rename/removal of `Queued`/`Running`/`AwaitingApproval`/`Done`/`Failed`/`Interrupted`).

## Definitions of done
- `cargo test -p remotease-jobs` passes, including a new test proving: a job cancelled while `AwaitingApproval` or `Running` ends in `Cancelled` state, and `resume_pending` does NOT resume a `Cancelled` job (only `Interrupted`).
- `POST /api/jobs/{id}/cancel` returns 200 and the job's state is `Cancelled` when queried afterward; a second cancel call on an already-`Done`/`Failed`/`Cancelled` job returns a 4xx (no-op on terminal states).
- `npm --prefix ui test` passes, including new tests: stop button appears only in cancellable states and calls `api.cancelJob`; `Card` with `collapsible` renders a chevron button, toggling it hides/shows the body and persists across a simulated reload (localStorage); Settings modal opens from the gear icon and contains working theme + update-check controls; sidebar "More" section no longer renders the appearance block.
- `npm --prefix ui run build` (tsc + vite build) succeeds with no type errors.
- Manually verified in the running desktop app (via `/verify` or equivalent): start a long-ish job, click Stop, confirm it moves to a visibly distinct "Cancelled" state and does not reappear as active after an app restart; minimize at least 2 cards on different pages, reload the app, confirm they're still minimized; open Settings via the gear icon, switch theme and accent, trigger check-for-updates, confirm both work identically to the old sidebar controls.

## Approval
- [x] Approved by user

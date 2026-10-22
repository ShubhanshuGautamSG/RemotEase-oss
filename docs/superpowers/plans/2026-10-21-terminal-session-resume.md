# Plan: terminal session resume + start directory

0. RED/GREEN `remotease-inventory`: migration 0013 + `ShellHistoryStore` (record, list newest-first, rename, end, delete, cap). Verify: `cargo test -p remotease-inventory`.
1. RED/GREEN `remotease-shell`: `ShellInfo` gains `cwd`, `operator`, `seq`; test via `list()`. Verify: `cargo test -p remotease-shell`.
2. RED/GREEN `remotease-web`: history routes; `list_shells` emits the new fields; `GET /api/fs/dirs` (dirs only, canonical, auth). Verify: `cargo test -p remotease-web`.
3. RED/GREEN `ui/src/api.ts`: `listShells`, `fsDirs`, `openShell(..., cwd)`. Verify: vitest.
4. RED/GREEN `Terminal.tsx`: unmount detaches only; attach-or-open by cli/box/operator; "New session" and "End session" buttons; reconnect re-attaches. Verify: vitest.
5. RED/GREEN `Terminal.tsx`: "Recent sessions" list (reopen/rename/delete) + "Start in" field + Browse, persisted, inline errors. Verify: vitest.
6. Lifecycle bug sweep (StrictMode, stale ids, gone session). Verify: full `npx vitest run`, `cargo test`, manual check in browser.

[x] Approved by user

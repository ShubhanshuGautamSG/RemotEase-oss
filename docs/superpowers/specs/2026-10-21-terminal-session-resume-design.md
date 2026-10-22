# Terminal: resume last session + choose start directory

## Problem
1. Leaving the Terminal page and returning loses the Claude/Devin/shell
   session. `Terminal.tsx` unmount cleanup `DELETE`s the shell, and
   selecting an agent always `POST /api/shells` a fresh one. The server
   already keeps the PTY alive and replays history on WS attach
   (`PtySession::subscribe_with_history`), so the data is there — the UI
   throws it away.
2. No way to pick the directory the shell/agent starts in.
   `OpenShellBody.cwd` exists server-side but `api.openShell` never sends
   it (always `$HOME`).
3. Edge-case bugs in the open/close lifecycle must not break this.

## Scope
- **Resume**: unmount only detaches (closes the WS), never kills the
  shell. On mount, and on selecting an agent, `GET /api/shells` is
  consulted; if a live (non-exited) shell exists for that cli (and the
  same remote box, if any), re-attach to the most recent one instead of
  spawning. "Open shell" with an existing live session re-attaches;
  a new explicit "New session" button spawns fresh (closing nothing).
- `ShellInfo`/`GET /api/shells` gain `cwd` (and `operator` flag) and a
  monotonically increasing `created_seq` so "most recent" is defined.
  Operator sessions only match when "Ask Remotease" is checked.
- Explicit close (new "End session" button, "use local host", or
  server-side child exit) still kills; reconnect banner re-attaches
  rather than respawning when the session is still live.
- **Directory**: a "Start in" field (path text input, default home,
  remembered in localStorage) plus a "Browse" dropdown listing
  subdirectories via new `GET /api/fs/dirs?path=` (local only, dirs
  only, no file contents, canonicalised, requires auth like all /api).
  Value is sent as `cwd` (remote: path on box, text only, no browse).
  Invalid/nonexistent dir → 400 `invalid_input` shown inline.
- Chosen directory is the agent's working/"trusted" folder; no change to
  the Landlock sandbox or operator workspace (operator ignores cwd).
- Fix lifecycle bugs found while doing this (StrictMode double mount
  spawning/closing, stale `shellId` after WS close, WS auto-reattach
  after server restart showing a clear "session gone" + respawn).

## Session history (added at approval)
- New table `shell_history` (migration `0013_shell_history.sql`) and
  `ShellHistoryStore` in `remotease-inventory`: `id`, `name`, `cli`,
  `cwd`, `vps_id`, `operator`, `created_at`, `last_opened_at`,
  `ended_at`. Rows are written by `ShellManager` when a shell opens
  (name = `<cli label> · <dir basename>`, user-renamable) and stamped
  `ended_at` on close/exit. Capped (newest 200) and control-char
  stripped. Stores metadata only — never terminal output.
- `GET /api/shells/history`, `PATCH /api/shells/history/{id}` (rename),
  `DELETE /api/shells/history/{id}`.
- UI "Recent sessions" list on the Terminal page: click a row that is
  still live to re-attach; otherwise it spawns a fresh shell with the
  same cli/cwd/box/operator (the PTY itself cannot survive a server
  restart, so "reopen" restores the setup, not the screen contents).

## Out of scope
Persisting sessions across server restarts, multi-tab split terminals,
file-picker for remote boxes, changing CLI trust prompts.

## Definition of done
- [ ] Rust tests: list returns cwd/seq; fs/dirs lists only dirs, rejects
      non-existent, no traversal outside what the user can read.
- [ ] UI tests (vitest): unmount does not call closeShell; mount re-attaches
      to existing live shell per cli; cwd is sent; New session spawns.
- [ ] `cargo test` for touched crates and `npx vitest run` pass.

[x] Approved by user

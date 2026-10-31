# Page Chat Review Remediation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix the six verified Devin Review findings on PR #108 while preserving the approved page-chat scope.

**Architecture:** Extend the persisted page-chat session state to distinguish established Claude transcripts from fresh sessions, recover interrupted rows safely, and reconstruct context from Remotease messages after restore. Route Linux process launches through the existing Landlock sandbox, and correct UI optimistic-state and retry presentation.

**Tech Stack:** Rust 2024, Tokio, SQLx/SQLite, Axum, existing Landlock launcher, React 19, TypeScript, Vitest. No new dependency.

**Spec:** `docs/superpowers/specs/2026-10-31-page-chat-review-remediation-design.md`

Status: **Approved**

[x] Approved by user

## Global Constraints

- Reuse the existing session ID only after a successful assistant turn has established resumable context.
- Never trust a persisted absolute workspace as a launch path; derive it from the configured data directory and fixed page key.
- Do not include Claude Code credentials or private transcript files in Remotease backups.
- Keep recovery serialized with the in-memory active-generation map.
- On Linux, never start page chat without the existing Landlock launcher; fail closed if unavailable.
- Preserve existing subscription authentication, MCP authorization, approval gates, and audit behavior.
- Commit each task's implementation after its targeted tests pass.

## Review Focus

1. **Repeated send after success** — invokes `--resume` with the page's existing session ID; test in Task 2.
2. **Restart during a generation** — orphaned `streaming` rows become retryable `interrupted` rows, while live generations remain untouched; test in Tasks 1–2.
3. **Backup restored under another data directory** — workspace is rebased and prior visible messages seed a new Claude session; test in Tasks 3–4.
4. **Preflight rejection and retry history** — no phantom user turn remains and only the latest failed attempt offers Retry; test in Task 6.
5. **Linux without Landlock** — page chat fails before Claude starts; a supported Linux launch excludes the Remotease data directory; test in Task 5.

---

### Task 1: Persist session readiness and recover stale attempts

**Files:**
- Create: `crates/remotease-inventory/migrations/0017_page_chat_recovery.sql`
- Modify: `crates/remotease-inventory/src/page_chat.rs`
- Test: `crates/remotease-inventory/tests/page_chat.rs`

**Interfaces:**
- Add `context_initialized: bool` to `PageChatSession`.
- Add `PageChatStore::update_session(page_key, claude_session_id, workspace, context_initialized)`.
- Add `PageChatStore::mark_context_initialized(page_key)`.
- Add `PageChatStore::interrupt_streaming(page_key) -> Result<u64>`.

- [x] **Step 1: Write failing store tests**

Test that a session starts uninitialized, can be updated after workspace/session rebasing, can be marked initialized, and only that page's `streaming` assistant rows become `interrupted`.

- [x] **Step 2: Run the inventory page-chat test**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-inventory --test page_chat`
Expected: FAIL because the session marker and recovery operation do not exist.

- [x] **Step 3: Add the migration and store methods**

Add a non-null integer `context_initialized` column with default false. Implement the session update and page-scoped streaming-to-interrupted update.

- [x] **Step 4: Re-run the inventory page-chat test**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-inventory --test page_chat`
Expected: PASS, including isolation between pages and preservation of non-streaming states.

### Task 2: Resume sessions and recover after restart

**Files:**
- Modify: `crates/remotease-shell/src/chat.rs`
- Modify: existing chat unit tests in `crates/remotease-shell/src/chat.rs`

**Interfaces:**
- Use the Task 1 store methods.

- [x] **Step 1: Add failing lifecycle tests**

Cover a later send using `--resume` after a completed turn; an uninitialized failed first attempt receiving a fresh session ID; load/retry recovery of orphaned streaming rows; and no recovery while that page has a live generation.

- [x] **Step 2: Run the focused shell chat tests**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat`
Expected: FAIL on the current unconditional `--session-id` send path and missing restart recovery.

- [x] **Step 3: Implement session selection and serialized recovery**

Choose `--resume` only when the session marker is initialized. Rotate the ID for retries after an uninitialized attempt. Before returning loaded messages or reserving a turn, reconcile orphaned streaming rows while holding the page-generation coordination lock.

- [x] **Step 4: Mark context ready only after a complete assistant turn**

Update `context_initialized` only after the assistant attempt reaches `complete`; failed or interrupted first attempts remain eligible for a fresh session on retry.

- [x] **Step 5: Re-run the focused shell chat tests**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat`
Expected: PASS for session selection and restart recovery.

### Task 3: Rebase restored workspaces and reconstruct context

**Files:**
- Modify: `crates/remotease-shell/src/chat.rs`
- Modify: existing chat unit tests in `crates/remotease-shell/src/chat.rs`

**Interfaces:**
- Use the Task 1 session update methods.
- Add a bounded context reconstruction helper over ordered `PageChatMessage` values and the current prompt.

- [x] **Step 1: Write failing workspace/context tests**

Test that a stale absolute workspace is never used as a launch directory, it rebases to `data_dir/page-chat/<page>`, its Claude ID rotates, and the reconstructed prompt includes prior user messages plus only the latest assistant attempt per turn within the character limit.

- [x] **Step 2: Run the focused shell chat tests**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat`
Expected: FAIL because `prepare_session` rejects a stale absolute workspace and context is not reconstructed.

- [x] **Step 3: Rebase the workspace without trusting its stored path**

Always derive the launch directory from `data_dir/page-chat/<page>`. If a persisted mapping points elsewhere, update it to the derived path, reset context readiness, and rotate the Claude session ID.

- [x] **Step 4: Replay bounded persisted context**

Reconstruct the initial prompt from persisted turns, selecting the latest assistant attempt per turn and applying the fixed character bound.

- [x] **Step 5: Re-run the focused shell chat tests**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat`
Expected: PASS for workspace rebase and bounded context reconstruction.

### Task 4: Reset Claude context markers when restoring a backup

**Files:**
- Modify: `crates/remotease-core/src/backup.rs`
- Test: `crates/remotease-core/tests/backup.rs`

- [x] **Step 1: Write a failing restore test**

Create a backup containing an initialized page-chat session and messages. Restore it and assert that the messages remain while the session is marked uninitialized.

- [x] **Step 2: Run the focused backup test**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-core --test backup restored_page_chat_rebuilds_claude_context`
Expected: FAIL because restore currently preserves the initialized marker.

- [x] **Step 3: Reset session readiness in the staged restored database**

Before swapping staged restore files into place, detect the page-chat table and clear its context-ready marker. Older supported backups without that table remain unchanged; restore failure must leave the existing data directory untouched.

- [x] **Step 4: Re-run the focused backup test**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-core --test backup restored_page_chat_rebuilds_claude_context`
Expected: PASS, preserving visible messages while requesting context reconstruction on next use.

### Task 5: Confine Linux page-chat processes with Landlock

**Files:**
- Modify: `crates/remotease-shell/src/chat.rs`
- Modify: `crates/remotease-core/src/platform.rs`
- Test: existing chat process tests and `crates/remotease-shell/src/sandbox.rs` tests
- Modify: `docs/agent-shell.md`

**Interfaces:**
- Add a `PageChatManager` builder for the sandbox launcher.
- Build the policy with the existing `sandbox::Policy::for_agent`, using the page workspace as writable and the Remotease data directory as denied.

- [x] **Step 1: Add failing sandbox launch tests**

Test that Linux chat launch uses the configured `sandbox-exec` launcher and policy arguments, and that missing launcher/Landlock support returns an actionable error before a Claude process is spawned. Keep non-Linux launch behavior unchanged.

- [x] **Step 2: Run the focused sandbox/chat tests**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell sandbox`
Expected: FAIL because page chat currently spawns Claude directly.

- [x] **Step 3: Wire the production launcher and fail-closed check**

Pass the current Remotease executable into `PageChatManager` only when Landlock is supported. On Linux, invoke it with `sandbox-exec` and the existing policy; refuse chat generation when the launcher is unavailable. Document the Linux sandbox behavior.

- [x] **Step 4: Re-run focused sandbox/chat tests**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell sandbox`
Expected: PASS; tests verify the Remotease data directory is not granted and no direct Linux Claude launch occurs. Linux-specific tests run in Linux CI.

### Task 6: Correct optimistic failure and retry UI states

**Files:**
- Modify: `ui/src/chat/ChatPanel.tsx`
- Test: `ui/src/chat/ChatPanel.test.tsx`

- [ ] **Step 1: Write failing UI tests**

Test that a rejected send reloads the persisted thread and removes an unaccepted optimistic exchange, and that a completed later retry leaves no Retry control on an earlier failed attempt.

- [ ] **Step 2: Run the focused panel test**

Run: `npm --prefix ui test -- --run src/chat/ChatPanel.test.tsx`
Expected: FAIL because catch handling leaves optimistic messages and renders Retry for every retryable state.

- [ ] **Step 3: Reload server state after send errors**

After a send rejection, fetch the persisted page conversation and replace the local thread; retain the visible error. This removes preflight-only turns while preserving server-persisted partial output.

- [ ] **Step 4: Restrict Retry to the latest assistant attempt**

Compute the latest assistant attempt per turn and render Retry only when that attempt is failed or interrupted.

- [ ] **Step 5: Re-run the focused panel test**

Run: `npm --prefix ui test -- --run src/chat/ChatPanel.test.tsx`
Expected: PASS for persisted-state recovery and latest-attempt retry visibility.

### Task 7: Full verification and PR update

**Files:**
- Review the complete diff; update `docs/agent-shell.md` if Linux sandbox behavior needs user-facing documentation.

- [ ] **Step 1: Run backend and UI suites**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test --workspace`
Run: `PATH="$HOME/.cargo/bin:$PATH" cargo clippy --workspace --all-targets -- -D warnings`
Run: `npm --prefix ui test`
Run: `npm --prefix ui run build`
Expected: All commands pass; report any pre-existing base-branch issue separately.

- [ ] **Step 2: Review scope and working tree**

Run: `git diff --check && git status --short`
Expected: Only files needed to address the six reviewed findings are changed.

- [ ] **Step 3: Commit and push the remediation**

Commit the verified changes on `page-scoped-claude-chat` and push to `origin`, updating PR #108.

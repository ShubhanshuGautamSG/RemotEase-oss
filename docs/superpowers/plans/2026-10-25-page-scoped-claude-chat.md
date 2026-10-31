# Page-Scoped Claude Chat Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add an on-demand chat panel to each Remotease top-level page, backed by the user's Claude Code subscription login and one persisted Claude session per page.

**Architecture:** Add a SQLite-backed page-chat store to `remotease-inventory` and a process/session manager to `remotease-shell`, reusing its Claude CLI resolution, operator brief, and MCP infrastructure. Expose authenticated load/send/stop routes from `remotease-web`, wire the service at startup, and build the panel from existing React primitives with streamed responses.

**Tech Stack:** Rust 2024, Tokio, Axum, SQLx/SQLite, existing `remotease-mcp` transport, React 19, TypeScript, Vitest, existing Remotease CSS primitives. No new UI or runtime dependency.

**Spec:** `docs/superpowers/specs/2026-10-25-page-scoped-claude-chat-design.md`

Status: **Approved**

[x] Approved by user

## Global Constraints

- One conversation per fixed top-level page key; do not derive workspace paths from arbitrary URL text.
- The panel starts closed and opens only after the user clicks the Ask AI button.
- At desktop widths, chat is an adjacent layout column; at narrow widths, it is an in-layout full-width view, never an overlay.
- Use the user's existing Claude subscription login through `claude -p`; do not add API credentials or silently fall back to API-key, gateway, or cloud-provider authentication.
- Only Remotease MCP tools are available to Claude; preserve existing capability authorization, `human_only` restrictions, destructive approvals, and audit.
- Never include the Remotease bearer token, provider secrets, or decrypted secret material in prompts, arguments, messages, or workspaces.
- Persist the Claude session ID, workspace mapping, and ordered visible messages in SQLite. Keep page workspaces stable across app restarts.
- Each generation is foreground and user-initiated. Closing the panel stops an active generation and preserves partial output as interrupted.
- Do not add a chat UI dependency or render model output as raw HTML.

## Review Focus

1. **Page-key traversal or unknown keys** — the web route rejects them before storage or filesystem access. Test in Task 8.
2. **Concurrent first messages for one page** — one mapping wins and no duplicate Claude session is created. Test in Task 1.
3. **Inherited API credentials in noninteractive mode** — the child cannot select API-key/gateway/cloud auth in place of subscription login, and the parent environment remains unchanged. Test in Task 5.
4. **Disconnect, stop, and child failure during streamed output** — child and MCP token are cleaned up; partial output is persisted as interrupted and no background generation remains. Test in Task 7.
5. **Cross-page session or actor leakage** — each page resumes only its own Claude ID and MCP actions are audited under that page's server-generated agent ID. Test in Task 7 and Task 9.

---

### Task 1: Persist one session mapping per page

**Files:**
- Create: `crates/remotease-inventory/migrations/0014_page_chat.sql`
- Create: `crates/remotease-inventory/src/page_chat.rs`
- Modify: `crates/remotease-inventory/src/lib.rs`
- Test: `crates/remotease-inventory/tests/page_chat.rs`

**Interfaces:**
- `Inventory::page_chat() -> PageChatStore`
- `PageChatStore::get_or_create(page_key: &str, claude_session_id: &str, workspace: &str) -> Result<PageChatSession>`
- `PageChatStore::get(page_key: &str) -> Result<Option<PageChatSession>>`

- [ ] **Step 1: Write failing mapping tests**

Test that first creation stores a mapping, repeated creation returns the original session ID/workspace, distinct page keys stay isolated, and concurrent creation for one key returns one winning mapping.

- [ ] **Step 2: Run tests to verify they fail**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-inventory --test page_chat`
Expected: FAIL because the page-chat store and migration do not exist.

- [ ] **Step 3: Implement only the page mapping store**

Create the page-session table with a unique `page_key`, Claude session ID, workspace path, and timestamps. Make `get_or_create` atomic and add the `Inventory::page_chat` accessor.

- [ ] **Step 4: Run tests to verify they pass**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-inventory --test page_chat`
Expected: PASS for isolation, persistence, and concurrent creation.

### Task 2: Persist idempotent user turns and assistant attempts

**Files:**
- Modify: `crates/remotease-inventory/migrations/0014_page_chat.sql`
- Modify: `crates/remotease-inventory/src/page_chat.rs`
- Modify: `crates/remotease-inventory/src/lib.rs`
- Modify: `crates/remotease-inventory/tests/page_chat.rs`

**Interfaces:**
- `PageChatStore::messages(page_key: &str) -> Result<Vec<PageChatMessage>>`
- `PageChatStore::record_user(page_key: &str, turn_id: &str, content: &str) -> Result<(PageChatMessage, bool)>`; the bool is true only when inserted.
- `PageChatStore::begin_assistant(page_key: &str, turn_id: &str) -> Result<PageChatMessage>` creates the next assistant attempt.
- `PageChatStore::append_assistant(message_id: i64, chunk: &str) -> Result<()>`
- `PageChatStore::finish_assistant(message_id: i64, state: AssistantMessageState) -> Result<()>`
- `AssistantMessageState` is `streaming | complete | interrupted | failed`; message roles are `user | assistant`.

- [ ] **Step 1: Write failing message-store tests**

Test oldest-first message ordering, incremental assistant chunks, complete/interrupted states, duplicate `(page_key, turn_id)` user submission returning the existing row without insertion, content mismatch rejection for a reused ID, and retry creating a new assistant attempt without a second user row.

- [ ] **Step 2: Run tests to verify they fail**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-inventory --test page_chat`
Expected: FAIL because message persistence and idempotency are absent.

- [ ] **Step 3: Implement message persistence**

Add an ordered message table with page key, `turn_id`, role, attempt number, text, state, and timestamps. Enforce uniqueness for `(page_key, turn_id, role, attempt)` and implement the store methods.

- [ ] **Step 4: Run tests to verify they pass**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-inventory --test page_chat`
Expected: PASS for ordered messages, idempotent user turns, and assistant retries.

### Task 3: Restrict page keys to known Remotease views

**Files:**
- Create: `crates/remotease-shell/src/chat.rs`
- Modify: `crates/remotease-shell/src/lib.rs`
- Test: `crates/remotease-shell/src/chat.rs` unit tests

**Interface:** `ChatPageKey` is a serde-compatible enum for `inventory`, `import`, `marketplace`, `dev`, `fleet`, `plugins`, `vms`, `jobs`, `terminal`, `activity`, and `backlog`; `as_str()` returns the lowercase key.

- [ ] **Step 1: Write failing `ChatPageKey` tests**

Test round-trip serialization for every valid view and rejection of unknown or traversal-shaped input.

- [ ] **Step 2: Run tests to verify they fail**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::page_key`
Expected: FAIL because `ChatPageKey` is absent.

- [ ] **Step 3: Implement the enum and parser**

Add the finite page enum in `chat.rs` and expose the chat module from `lib.rs`. Do not accept path or URL fragments as page keys.

- [ ] **Step 4: Run tests to verify they pass**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::page_key`
Expected: PASS for every view and invalid-key case.

### Task 4: Build discrete Claude CLI arguments

**Files:**
- Modify: `crates/remotease-shell/src/chat.rs`
- Test: `crates/remotease-shell/src/chat.rs` unit tests

**Interface:** `ClaudeInvocation::args(...) -> Vec<OsString>` returns the complete argv for one new or resumed user turn.

- [ ] **Step 1: Write failing argv tests**

Test a first turn uses `-p`, `--session-id`, `--output-format stream-json`, `--verbose`, `--include-partial-messages`, strict per-invocation MCP config, disabled built-in tools, only the Remotease MCP tool, and local-only setting sources. Test a resumed turn uses `--resume` with the saved ID. Test prompts containing spaces, quotes, newlines, and shell metacharacters remain one argv element.

- [ ] **Step 2: Run tests to verify they fail**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::invocation`
Expected: FAIL because the invocation planner is absent.

- [ ] **Step 3: Implement the argv planner**

Use Claude-compatible UUIDs for first sessions and saved IDs for resume. Keep every option and prompt as a discrete `OsString`; reuse the existing operator restriction flags.

- [ ] **Step 4: Run tests to verify they pass**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::invocation`
Expected: PASS for first-turn, resume, tool restriction, and prompt argument cases.

### Task 5: Enforce subscription authentication for print mode

**Files:**
- Modify: `crates/remotease-shell/src/chat.rs`
- Test: `crates/remotease-shell/src/chat.rs` unit and fake-process tests

**Interfaces:**
- `subscription_env() -> Vec<(OsString, Option<OsString>)>` removes child-only API-key, gateway, and cloud-provider overrides without mutating the parent environment.
- `check_subscription_auth(claude: &Path, env: &[(OsString, Option<OsString>)]) -> Result<(), ChatError>` runs `claude auth status` and accepts only `authMethod == "claude.ai"`.

- [ ] **Step 1: Write failing auth tests**

Test that API key, bearer token, custom base URL, cloud-provider selection, and provider endpoint overrides are removed from the child environment while parent variables remain unchanged. Test `claude auth status` accepts `claude.ai` and rejects `api_key`, `api_key_helper`, `oauth_token`, `none`, malformed JSON, and nonzero exit.

- [ ] **Step 2: Run tests to verify they fail**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::subscription`
Expected: FAIL because auth filtering and status validation are absent.

- [ ] **Step 3: Implement filtered environment and auth preflight**

Use the same filtered environment for `auth status` and each `-p` invocation. Fail with an actionable auth message before creating a page mapping; do not change the parent environment or user settings.

- [ ] **Step 4: Run tests to verify they pass**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::subscription`
Expected: PASS for subscription-only selection and all negative auth cases.

### Task 6: Create per-page workspace and MCP context

**Files:**
- Modify: `crates/remotease-shell/src/chat.rs`
- Modify: `crates/remotease-shell/src/lib.rs`
- Test: `crates/remotease-shell/src/chat.rs` unit tests

**Interfaces:**
- `PageChatManager::load(page: ChatPageKey) -> Result<PageChatConversation, ChatError>`
- `PageChatManager::page_brief(page: ChatPageKey) -> Result<String, ChatError>`
- `PageChatConversation` contains the page key, ordered messages, and whether a generation is active.

- [ ] **Step 1: Write failing workspace/context tests**

Test that loading a new page returns an empty conversation without creating a Claude session or starting a process; first-turn preparation uses one stable workspace per page under the data directory; two page keys get distinct paths/session IDs; the brief names the page and includes only non-secret operator context; and each invocation's MCP credential/config is unique and temporary.

- [ ] **Step 2: Run tests to verify they fail**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::workspace`
Expected: FAIL because `PageChatManager` is absent.

- [ ] **Step 3: Implement page-chat preparation**

Construct `PageChatManager` with the existing `Inventory`, `Registry`, `Jobs`, `McpHttpTransport`, bind address, and data directory. Reuse the existing CLI resolver and operator context renderer. Create stable workspace paths only for a valid first message; keep MCP config files short-lived.

- [ ] **Step 4: Run tests to verify they pass**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::workspace`
Expected: PASS for lazy creation, page isolation, stable paths, and context safety.

### Task 7: Stream Claude output and enforce turn lifecycle

**Files:**
- Modify: `crates/remotease-shell/src/chat.rs`
- Modify: `crates/remotease-shell/Cargo.toml`
- Test: `crates/remotease-shell/src/chat.rs` process tests

**Interfaces:**
- `PageChatManager::send(page: ChatPageKey, turn_id: String, content: String) -> Result<mpsc::Receiver<ChatEvent>, ChatError>`
- `PageChatManager::retry(page: ChatPageKey, turn_id: String) -> Result<mpsc::Receiver<ChatEvent>, ChatError>`
- `PageChatManager::stop(page: ChatPageKey) -> Result<bool, ChatError>`
- `ChatEvent` is tagged as `delta { text }`, `done`, or `error { message }`.

- [ ] **Step 1: Write failing fake-CLI tests**

Test `stream_event` text delta parsing and non-text event ignoring, complete/nonzero exits, partial output marked `interrupted`, duplicate `turn_id` rejected without a second process, retry reusing one user row, and one active child per page. Test stop and consumer disconnect terminate the child. Assert MCP `human_only` tools are absent, destructive actions remain approval-gated, and audit rows use the stable server-issued page actor. Assert the MCP token/config is revoked/removed on every exit path.

- [ ] **Step 2: Run tests to verify they fail**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::process`
Expected: FAIL because turn execution and stream parsing are absent.

- [ ] **Step 3: Implement the process lifecycle**

Enable Tokio process and I/O features. Persist the user turn by `turn_id`, launch Claude with the page session/workspace and restricted MCP config, parse newline-delimited stream-json text deltas, and persist assistant chunks. Retry creates only a new assistant attempt. Keep one child per page and clean up the child, MCP token, and temporary config on all exit paths.

- [ ] **Step 4: Run tests to verify they pass**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell chat::tests::process`
Expected: PASS for streaming, idempotency, approvals, cancellation, and cleanup.

### Task 8: Add authenticated conversation-load route

**Files:**
- Modify: `crates/remotease-web/src/lib.rs`
- Create: `crates/remotease-web/src/chat.rs`
- Modify: `crates/remotease-web/tests/route_matrix.rs`
- Create: `crates/remotease-web/tests/page_chat.rs`
- Modify: `crates/remotease-core/src/platform.rs`

**Interfaces:**
- Add `AppState::with_page_chat(PageChatManager)`.
- `GET /api/ai-chat/{page}` returns `PageChatConversation`.
- Parse `page` into `ChatPageKey` before storage or filesystem access. Route remains under bearer middleware.

- [ ] **Step 1: Write failing load-route tests**

Test 401 without bearer auth, empty and restored conversation responses, invalid page key rejection, and that GET never creates a session/workspace or launches Claude. Add the GET route to the route matrix.

- [ ] **Step 2: Run tests to verify they fail**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-web --test page_chat load && PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-web --test route_matrix`
Expected: FAIL because the route and state wiring are absent.

- [ ] **Step 3: Implement the load route and startup wiring**

Add the manager to `AppState`, construct it in `remotease-core/src/platform.rs` using existing platform services, and implement the authenticated GET handler.

- [ ] **Step 4: Run tests to verify they pass**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-web --test page_chat load && PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-web --test route_matrix`
Expected: PASS for auth, page validation, lazy behavior, and route coverage.

### Task 9: Add send, retry, stop, and SSE routes

**Files:**
- Modify: `crates/remotease-web/src/lib.rs`
- Modify: `crates/remotease-web/src/chat.rs`
- Modify: `crates/remotease-web/tests/route_matrix.rs`
- Modify: `crates/remotease-web/tests/page_chat.rs`

**Interfaces:**
- `POST /api/ai-chat/{page}/messages` accepts `{ "turn_id": string, "content": string }`.
- `POST /api/ai-chat/{page}/messages/{turn_id}/retry` reuses the persisted user message.
- `DELETE /api/ai-chat/{page}/generation` stops that page's active turn.
- Stream each tagged `ChatEvent` as one `data: <JSON>\n\n` SSE frame.

- [ ] **Step 1: Write failing turn-route tests**

Test empty/oversized content rejection, duplicate send and retry semantics, JSON event frame ordering, disconnect cancellation, stop affecting only the selected page, and all three routes requiring bearer auth. Add all route templates to the route matrix.

- [ ] **Step 2: Run tests to verify they fail**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-web --test page_chat turns && PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-web --test route_matrix`
Expected: FAIL because send/retry/stop routes are absent.

- [ ] **Step 3: Implement turn routes**

Validate page and turn IDs before manager calls, cap message input, map manager errors to stable HTTP responses, stream the documented JSON SSE envelope, and cancel on a dropped response body.

- [ ] **Step 4: Run tests to verify they pass**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-web --test page_chat turns && PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-web --test route_matrix`
Expected: PASS for auth, validation, idempotency, streaming, stop, and route coverage.

### Task 10: Add typed frontend API and SSE parser

**Files:**
- Modify: `ui/src/api.ts`
- Modify: `ui/src/api.test.ts`
- Create: `ui/src/chat/stream.ts`
- Create: `ui/src/chat/stream.test.ts`

**Interfaces:**
- Add TypeScript types matching `ChatPageKey`, `PageChatConversation`, `ChatMessage`, and `ChatEvent`.
- `api.pageChat(page)` loads a conversation.
- `api.sendPageChat(page, turnId, content, signal, onEvent)` sends one idempotent message using the existing bearer token and forwards parsed SSE events.
- `api.retryPageChat(page, turnId, signal, onEvent)` retries the saved turn without posting another user message.
- `api.stopPageChat(page)` sends the authenticated stop request.
- `parseChatStream(reader: ReadableStreamDefaultReader<Uint8Array>, onEvent: (event: ChatEvent) => void) -> Promise<void>` incrementally parses JSON SSE frames across arbitrary byte/chunk boundaries.

- [ ] **Step 1: Write failing API and parser tests**

Test SSE frames split across chunks, multiple events in one chunk, final event without a trailing newline, malformed frames being ignored safely, bearer auth on all four requests, stable reuse of `turn_id` for retry, and abort signal propagation.

- [ ] **Step 2: Run tests to verify they fail**

Run: `npm --prefix ui test -- src/chat/stream.test.ts src/api.test.ts`
Expected: FAIL because the stream parser and page-chat API methods are absent.

- [ ] **Step 3: Implement the API and parser**

Reuse existing API error handling and token storage. Parse only the documented event envelope; do not use `innerHTML` or trust model-provided markup.

- [ ] **Step 4: Run tests to verify they pass**

Run: `npm --prefix ui test -- src/chat/stream.test.ts src/api.test.ts`
Expected: PASS for stream chunking, auth, abort, and errors.

### Task 11: Build the accessible chat panel

**Files:**
- Create: `ui/src/chat/ChatPanel.tsx`
- Create: `ui/src/chat/ChatPanel.test.tsx`
- Modify: `ui/src/Icons.tsx`

**Interfaces:**
- `ChatPanel` takes `page`, `pageLabel`, `onClose`, and `onOpenJobs` props.
- It loads the current thread on mount, creates one `crypto.randomUUID()` turn ID per new user message, sends through `api.sendPageChat`, renders persisted messages and live deltas, and stops the active request on close/unmount. Retrying a failed/interrupted turn calls `api.retryPageChat` with the same turn ID.

- [ ] **Step 1: Write failing component tests**

Test loading/empty/error states, existing conversation rendering, submit/Enter behavior, streamed assistant output, disabled duplicate send while busy, retry reuses the same user message/turn ID, stop on close, partial interrupted output, an accessible “Open Jobs” action that calls `onOpenJobs`, focusable close button, and accessible labels/live status.

- [ ] **Step 2: Run tests to verify they fail**

Run: `npm --prefix ui test -- src/chat/ChatPanel.test.tsx`
Expected: FAIL because `ChatPanel` is absent.

- [ ] **Step 3: Implement the panel and styling**

Use existing `Button`, `Card`, and design tokens. Render model content as escaped text with preserved whitespace. Add the accessible panel structure, message viewport, composer, loading/error states, a consistent inline sparkles icon, and clear guidance that approval-gated actions are reviewed in Jobs with an “Open Jobs” control; layout rules are added in Task 13.

- [ ] **Step 4: Run tests to verify they pass**

Run: `npm --prefix ui test -- src/chat/ChatPanel.test.tsx`
Expected: PASS for the tested thread, streaming, stop, and accessibility behaviors.

### Task 12: Integrate page-scoped chat state and Ask AI button

**Files:**
- Modify: `ui/src/App.tsx`
- Create: `ui/src/App.chat.test.tsx`

**Interfaces:**
- Add page-chat-open state scoped to the current `View`; page navigation closes the panel.
- Add one titlebar Ask AI button visible in every top-level view; opening it passes the current view key and label to `ChatPanel`.

- [ ] **Step 1: Write failing app integration tests**

Test chat is closed initially; clicking Ask AI opens a panel for the current page; closing and reopening restores that page's thread; switching top-level pages closes the panel; opening chat does not call the message endpoint; and the button is absent on token gate/onboarding screens.

- [ ] **Step 2: Run tests to verify they fail**

Run: `npm --prefix ui test -- src/App.chat.test.tsx`
Expected: FAIL because App has no page-chat state or Ask AI button.

- [ ] **Step 3: Implement App state and button integration**

Render the shared Ask AI control in the existing titlebar for every active top-level page. Clicking opens only that page's conversation; navigating changes page context and closes chat; token gate/onboarding never render the control.

- [ ] **Step 4: Run tests to verify they pass**

Run: `npm --prefix ui test -- src/App.chat.test.tsx`
Expected: PASS for closed-by-default, click-only activation, page scoping, and navigation behavior.

### Task 13: Add responsive non-overlapping panel layout

**Files:**
- Modify: `ui/src/styles.css`
- Modify: `ui/src/App.tsx`
- Test: `ui/src/App.chat.test.tsx`

**Interface:** Use a `data-chat-open` state on the app shell. CSS switches between split layout at `min-width: 1180px` and a full-width in-layout chat view below that breakpoint.

- [ ] **Step 1: Write failing layout-state tests**

Test that opening chat adds `data-chat-open`, page content and the panel remain siblings, and closing removes the state. Confirm that no modal/scrim/portal is introduced.

- [ ] **Step 2: Run tests to verify they fail**

Run: `npm test -- src/App.chat.test.tsx`
Expected: FAIL because the layout state and CSS are absent.

- [ ] **Step 3: Implement the responsive layout**

Use sibling grid columns at `min-width: 1180px`, with a 23rem assistant column and min-width-safe main content. Below 1180px, render chat as the full app content view with a back/close control. Do not use fixed positioning, a scrim, or an overlay.

- [ ] **Step 4: Run tests to verify they pass**

Run: `npm --prefix ui test -- src/App.chat.test.tsx`
Expected: PASS for layout state and non-overlay behavior.

- [ ] **Step 5: Visually verify desktop and narrow layouts**

Use the existing Remotease local UI testing workflow at 1440px and 390px. Confirm the desktop panel narrows the main content without covering it, the narrow layout switches in-flow to chat, and close/navigation restores focus to the page.

Expected: the panel is usable at both widths, with no overlay, clipped composer, or inaccessible navigation.

### Task 14: Document page chat and its subscription requirements

**Files:**
- Modify: `docs/agent-shell.md`

- [ ] **Step 1: Update the guide**

Document the page-level entry point, one session per page, foreground user-triggered requests, stop behavior, the required `claude.ai` subscription login, and no API-key/alternate-provider fallback. Preserve the existing Terminal operator instructions.

- [ ] **Step 2: Verify the documentation**

Manually confirm each required item is present and the prior operator instructions remain unchanged.

### Task 15: Run complete verification and review invariants

**Files:**
- Test: `crates/remotease-inventory/tests/page_chat.rs`
- Test: `crates/remotease-shell/src/chat.rs`
- Test: `crates/remotease-web/tests/page_chat.rs`
- Test: `crates/remotease-web/tests/route_matrix.rs`
- Test: `ui/src/chat/stream.test.ts`
- Test: `ui/src/chat/ChatPanel.test.tsx`
- Test: `ui/src/App.chat.test.tsx`

- [ ] **Step 1: Run targeted and complete test suites**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-inventory && PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-shell && PATH="$HOME/.cargo/bin:$PATH" cargo test -p remotease-web && npm --prefix ui test && npm --prefix ui run build`
Expected: all commands exit 0.

- [ ] **Step 2: Run workspace security checks**

Run: `PATH="$HOME/.cargo/bin:$PATH" cargo deny check` and `npm --prefix ui audit --audit-level=high`.
Expected: no new findings from this feature. The current audit has pre-existing findings: RUSTSEC-2026-0387 (`crypto-bigint 0.7.5`), RUSTSEC-2026-0385 (`ctutils 0.4.2`), RUSTSEC-2026-0386 (`tokio 1.53.1`), and the high-severity `undici 8.11.2` advisory via `jsdom 30.1.1`. Treat lockfile remediation as a separate, user-authorized task; do not change dependency policy or hide any finding.

- [ ] **Step 3: Review the final diff and invariants**

Verify no chat UI dependency was added; no bearer token, API credential, or secret material is logged or persisted; page keys cannot select arbitrary paths; all new `/api` routes are covered in `route_matrix.rs`; every chat action remains behind MCP/registry auth, approvals, and audit; and no chat layout overlays page content.

Expected: every spec requirement maps to an implementation and a test, and any unresolved environment limitation or pre-existing advisory is reported plainly.

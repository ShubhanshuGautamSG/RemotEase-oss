# Page-Scoped Claude Chat — Design

Status: **Approved**

[x] Approved by user

## Intent

Give Remotease users an on-demand AI chat panel on each top-level page. The
panel uses the user's already-authenticated Claude Code CLI in print mode,
not an Anthropic API integration. Each top-level page has one persistent
conversation, so returning to a page restores the same conversation and
its messages.

When enabled, Claude can use Remotease capabilities through MCP. Existing
authorization, human approval gates, and audit attribution remain in force.
The chat is user-driven: opening a panel does not start a model request, and
each request starts only after the user sends a message.

## Current state and constraints

- The frontend is a React/Vite SPA with custom Remotease UI primitives.
- The Rust/Axum web surface authenticates `/api/*` requests with the existing
  bearer token.
- `remotease-shell` already launches Claude Code in an operator mode with a
  generated capability brief and MCP wiring. Its process is PTY-based, and
  its MCP credential is tied to the lifetime of that shell; this chat needs
  a noninteractive `claude -p` invocation path rather than a terminal panel.
- Operator capabilities already pass through the registry, which applies
  authorization, schema checks, approval requirements, and audit logging.
- Claude Code supports print mode and resuming a session by ID. Its
  authentication precedence means inherited API-key, gateway, or cloud
  provider settings can override a saved Claude subscription login in
  noninteractive mode. The chat child must use the user's existing
  subscription login, not those alternate credentials. The CLI must be
  installed and authenticated by the user; Remotease must not request or
  store an API key.
- The current UI uses a hand-built component system. The user chose a custom
  UI instead of adding a chat UI library.

## Goals

1. Show a clearly labeled Ask AI button on each top-level page. The panel
   starts closed and opens only after that button is clicked.
2. On desktop, show chat in a right-side layout column while shrinking the
   main content area; never cover or obscure the page. At narrow widths, chat
   becomes a full-width in-layout view with an explicit way back to the page,
   not an overlay.
3. Maintain one conversation per top-level page key (for example, `fleet` or
   `inventory`), independent of browser reloads and Remotease restarts.
4. On the first user message, create a stable Claude session ID and a private
   per-page working directory under Remotease's data directory. Persist the
   page key, Claude session ID, and workspace mapping in Remotease's SQLite
   database. Reuse the ID and workspace for later messages from that page.
5. Persist chat messages in Remotease so the visible thread can be restored
   without relying on the CLI's transcript format. Reuse Claude's own session
   through its resume flag so model context continues as well.
6. Stream responses into the chat and provide clear sending, failure, retry,
   and stop states. Do not start a CLI process simply because a user opened
   the panel.
7. When agent actions are enabled, make Remotease MCP capabilities the only
   Claude tools available. Keep destructive actions behind the existing
   human approval flow and show the user how to reach the approval in
   Remotease.
8. Keep session and message APIs behind the existing local bearer-auth
   surface. Never place the Remotease bearer token, provider secrets, or
   decrypted secret material in prompts, CLI arguments, chat messages, or
   workspaces.

## Out of scope

- Multiple named conversations per page, conversation search, or cross-page
  conversation sharing.
- Attachments, voice input, model selection, cloud sync, or a new hosted AI
  service.
- Enabling Claude's general shell, file-edit, or browser tools in this chat.
- Automatically running work in the background, including after the user
  closes the panel or Remotease exits.
- Replacing the existing Terminal/Ask Remotease experience.

## Anti-goals

- Do not overlay, float above, or obscure the page content on desktop.
- Do not fall back to an API key or a different provider if Claude Code is
  missing, unauthenticated, or fails.
- Do not let inherited environment credentials silently turn a subscription
  chat into API-key, gateway, or cloud-provider usage.
- Do not bypass Remotease's capability registry, approval gates, or audit.
- Do not use caller-provided page strings as filesystem paths or shell text.
- Do not delete saved session history or its workspace silently.

## Approaches considered

### A. Custom Remotease chat with local Claude CLI — selected

Use the existing React components and styling, with a new chat panel and
backend endpoints that manage `claude -p` invocations. This avoids introducing
a chat UI dependency and fits the app's established design. It requires
Remotease to implement and test message rendering, streaming, accessibility,
and request lifecycle states.

### B. assistant-ui with a custom backend adapter

Use the MIT-licensed [assistant-ui](https://github.com/assistant-ui/assistant-ui)
React primitives and adapt them to the local Claude process API. It offers
ready-made chat interaction patterns, but adds a third-party UI dependency
and still requires a custom process and MCP backend.

### C. CopilotKit

CopilotKit offers broad agent-app and generative UI features. Those are not
needed for a single local conversation per page, so its additional framework
surface is not justified for this feature.

The user chose Approach A to keep the UI in Remotease's existing component
system and avoid adding a chat UI dependency.

## Proposed behavior

### Page and panel lifecycle

- The page key comes from Remotease's fixed top-level view identifier, not
  the URL's arbitrary query text or a record name.
- Every eligible top-level page has an Ask AI button. Clicking it opens the
  chat for the currently selected page; it does not open chat on initial
  load, navigation, or reload.
- Navigating to another top-level page closes the open panel. The next page's
  button opens that page's own conversation.
- At desktop widths, the assistant and page are sibling layout columns. At
  narrow widths, the assistant takes the app content area as a full-width
  view, with a back/close control. The exact breakpoint follows existing
  responsive conventions.
- The chat header identifies the page conversation. The thread restores
  persisted messages when opened.

### Session and workspace persistence

- A database row maps each allowed page key to one generated Claude session
  ID and one stable workspace path.
- A first user message creates the mapping and invokes Claude with the
  session ID. Subsequent messages resume that same ID from that page's
  workspace.
- Workspace directories live outside managed user projects under the
  Remotease data directory. They remain stable across process restarts;
  they are not OS temporary directories that disappear on reboot.
- The mapping and transcript remain until an explicit, separately designed
  reset/clear action exists. This version does not silently prune active page
  workspaces.
- Store user and assistant messages with ordering and timestamps. Persist
  the user message before starting the process, and persist assistant output
  as it is streamed so reloads do not lose completed or partial content.

### Claude process and Remotease actions

- Resolve the installed `claude` executable using the existing CLI search
  path conventions and pass arguments as discrete process arguments; never
  interpolate user text into a shell command.
- Invoke Claude Code in print mode using the persisted session ID and the
  page workspace. Inherit the user's existing Claude Code authentication
  login; do not add API credentials. Before spawning, prevent inherited
  API-key, gateway, and cloud-provider environment settings from taking
  precedence over the subscription login. Do not modify the parent
  Remotease process environment or the user's saved Claude Code settings. If
  the subscription login cannot be used, fail with actionable guidance
  rather than switching authentication modes.
- Configure the CLI with a page-scoped Remotease MCP connection and disable
  Claude's non-Remotease tools. Use an ephemeral MCP credential for the
  running invocation and revoke it when the process exits. MCP calls use a
  server-issued agent identity derived from the stored page conversation,
  not a browser-supplied actor name.
- Provide a page-relevant context brief that contains only non-secret
  information. Use the existing operator brief and capability catalog
  patterns where appropriate. Do not include secrets or the Remotease bearer
  token.
- `human_only` capabilities stay unavailable to the agent. Destructive
  capabilities retain their approval gates; Claude cannot approve its own
  work. Calls remain visible in the existing audit and job surfaces.
- If Claude is not installed or authenticated, show an actionable error and
  do not create a fake/empty conversation mapping.
- The interaction remains foreground and human-initiated. The UI can stop
  an in-progress invocation; errors are visible and retry does not duplicate
  a message or start a second concurrent turn for the same page.
- Closing the chat while a generation is active stops that invocation and
  preserves the partial response as interrupted; reopening the panel does
  not resume generation automatically.
- The feature must remain user-present and foreground. Confirm the intended
  Claude Code subscription usage is compatible with current provider terms;
  do not run unattended prompts or background jobs.

### Message presentation and accessibility

- Use Remotease's existing typography, colors, spacing, controls, and
  responsive patterns. Keep the message list independently scrollable and
  keep the composer reachable at the bottom of the panel.
- Distinguish user, assistant, and in-progress output. Provide keyboard
  submission controls, visible focus, accessible button labels, and
  reduced-motion behavior consistent with the app.
- Render model output as text-safe content; never inject raw HTML. Rich
  Markdown rendering is not required for the first version unless it can be
  implemented safely without introducing an unapproved dependency.

## Persistence and API shape

The implementation may choose exact endpoint names and stream protocol, but
it must support:

- Fetching a page's existing conversation and ordered messages.
- Sending one user message and receiving streamed assistant output.
- Stopping the active generation.
- Recording user/assistant messages and the Claude session mapping in SQLite.

The page key must be validated against the finite set of supported
top-level views on the server. The server owns session creation and the
mapping; clients cannot choose a Claude session ID, workspace path, or agent
identity. Requests are subject to bounded message and body sizes.

## Verification and definition of done

- A page chat is closed on initial load and opens only from its Ask AI
  button.
- Opening chat without sending a message does not launch Claude.
- Each top-level page receives one distinct mapping; revisiting the page
  restores its same messages and resumes its same Claude session.
- Closing/reopening the app preserves the mapping and conversation.
- Tests cover page-key validation, first-session creation, session reuse,
  persisted message ordering, process failure, stop/cancel behavior, and
  per-page isolation.
- Tests prove no bearer token or secret material enters the Claude prompt,
  argv, workspace, or user-visible transcript.
- MCP calls from chat are attributed to the server-issued agent identity;
  `human_only` tools remain denied and destructive operations still require
  the existing human approval.
- UI tests cover desktop non-overlap/reflow, narrow-screen full-width mode,
  keyboard use, focus, loading/error states, and the closed-by-default rule.
- Existing UI, backend, and security tests continue to pass.

## Open implementation choices

- The exact streaming protocol and whether it reuses the existing shell
  WebSocket machinery or uses a dedicated endpoint.
- The exact SQLite migration and whether chat persistence belongs in the
  existing registry database or a dedicated store module.
- The page-specific context included in the initial system prompt, subject
  to the no-secret constraint.
- The exact stop semantics for Claude Code process trees on each supported
  platform.

These are implementation choices and must not change the scope or safety
requirements above.

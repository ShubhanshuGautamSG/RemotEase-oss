# Page Chat Review Remediation Design

Status: **Approved**

[x] Approved by user

## Intent

Address the six verified Devin Review findings on PR #108 without changing
the page-scoped chat product scope or adding dependencies.

## Goals

1. Resume an established Claude session for each later page-chat turn. A
   session that has not completed an assistant turn must remain recoverable
   without attempting to resume a transcript that may not exist.
2. Convert persisted assistant rows left in `streaming` by a Remotease
   restart to `interrupted` before loading or retrying them, but never while
   that page has a live in-process generation.
3. Keep workspaces rooted in the current Remotease data directory, not an
   absolute path copied from a backup. Backups preserve Remotease's visible
   chat messages but not Claude's private transcript files. Restored sessions
   rebuild model context from saved messages in a fresh Claude session.
4. Remove optimistic messages from the UI when a send fails before the
   server persists the turn. Show retry only on the latest failed or
   interrupted assistant attempt for a turn.
5. On Linux, run Claude through Remotease's existing Landlock launcher and
   page-chat workspace policy. Refuse to start page chat when Landlock is
   unavailable instead of running unconfined. Preserve the existing
   non-Linux behavior.

## Out of scope

- Including Claude Code authentication state or private transcript files in
  Remotease backups.
- Changing page-chat APIs, approval semantics, the supported page keys, or
  the existing Claude subscription authentication requirement.
- Adding a new sandbox implementation for non-Linux operating systems.
- Changing the existing operator-shell sandbox policy.

## Design

The page-chat session row will track whether Claude has successfully
established resumable context. Only completed assistant turns mark it
established. Failed or interrupted initial attempts use a fresh session ID
on retry; subsequent new turns resume only an established session.

When restoring a backup, clear the established-context marker for every
page-chat session. On first use, rebase a valid saved page workspace to the
current deterministic `data_dir/page-chat/<page>` location and create a new
Claude session ID. Reconstruct the initial prompt from persisted user
messages and the latest assistant attempt for each turn, keeping the most
recent context within a fixed size bound. Do not trust or launch from the
absolute workspace path stored in the backup.

Reconciliation of orphaned assistant rows and reservation of a new
generation must be serialized against the in-memory active-generation map.
An active page is never reconciled.

The UI refreshes the page conversation from the server after a failed send,
which preserves server-persisted partial turns and removes unaccepted
optimistic turns. A retry control is available only on the latest retryable
assistant attempt for its turn.

On Linux, the production `PageChatManager` receives the current Remotease
executable as its sandbox launcher. Claude runs via `sandbox-exec` with the
page workspace writable and Remotease's protected data directory denied by
the existing `Policy::for_agent`. If Landlock is unavailable, generation
returns an actionable error before invoking Claude. Unit tests may inject a
test launcher. Non-Linux platforms retain their current process launch path.

## Definition of done

- A second successful page-chat turn invokes Claude with `--resume` and the
  stored session ID; an unestablished session is not resumed.
- Restart recovery marks orphaned streaming assistant attempts interrupted
  and makes them retryable without touching a live generation.
- Restored chats rebase their workspace, use a fresh Claude session, and
  include bounded persisted conversation context without storing Claude
  transcripts or credentials in the backup.
- A rejected or preflight-failed send leaves no phantom user/assistant pair
  with an unusable Retry button; retry is offered only on the latest attempt.
- Linux chat launches only through Landlock and refuses generation when the
  kernel cannot enforce the sandbox.
- Targeted Rust and UI tests, full workspace Rust tests, Clippy, UI tests,
  and the UI production build pass.

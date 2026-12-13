# Agent shells: your agentic CLI, wired into the platform

An agent shell spawns an agentic CLI (claude, devin, aider, codex,
gemini, or a plain `sh`) under a PTY and hands it two things: a
generated context doc (inventory names/statuses, installed apps,
recent jobs — opaque `kind:ulid` refs only, never secret material;
`remotease-shell` does not even depend on `remotease-secrets`) and an
MCP client config pointing at the platform's registry. The agent then
calls capabilities as MCP tools — same auth, same approval gates, same
audit as the web UI, attributed `agent:<session id>`.

The browser drives the pty over `WS /ws/shells/{id}` (xterm.js ↔
`portable-pty`): keystrokes in, output out, SIGWINCH on resize. A
reaper drops the session when the child exits, so dead shells never
pile up for the server lifetime. There is deliberately **no session
persistence** — the shell dies with the connection; durable work
belongs in jobs, not in tmux.

```bash
remotease token show             # prints the bearer session token
TOKEN=...
```

## Local shells

```bash
curl -s http://127.0.0.1:7480/api/shells \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"cli": "claude", "cwd": "/srv/app"}'
# => {"id": "01J…"}   — attach at WS /ws/shells/01J…?ticket=<ws-ticket>
```

The browser mints a single-use, 30-second ticket with
`POST /api/ws-ticket` (bearer-authed) and redeems it on the upgrade via
`?ticket=` — the session token never crosses the WS handshake. `?token=`
still works for non-browser clients (scripts, `websocat`) but is
deprecated and logged server-side; prefer tickets everywhere.

`POST /api/shells{cli, cwd?}` (re)writes `{data_dir}/context.md` plus a
`{data_dir}/remotease.mcp.json` fragment — stdio transport: the CLI
launches the platform binary's own `mcp` subcommand
(`remotease --data-dir <dir> mcp`) — then spawns the CLI under
`portable-pty` rooted at `cwd` (your home when absent) with
`REMOTEASE_MCP_CONFIG`/`REMOTEASE_CONTEXT` exported. CLIs with a
documented MCP flag get it as spawn args — `claude --mcp-config`; codex
and gemini keep MCP config in user-level files, so they get none, and
aider has no MCP client. A missing binary fails closed with
`cli_not_installed` (422) carrying an install hint — the shell never
auto-installs a CLI.

`DELETE /api/shells/{id}` kills the child and drops the session (404
when already gone).

### Installing a missing CLI — `cli.bootstrap` / `cli.status`

When a local `POST /api/shells` fails `cli_not_installed` for an
npm-managed CLI (claude, codex, gemini), the Terminal page offers a
one-click install. `cli.bootstrap {cli}` runs as a durable,
long-running job: it downloads the **pinned** Node.js LTS tarball —
URL + SHA256 constants in
`crates/remotease-platform-caps/src/node_dist.rs`, checksum-verified
before extraction (a mismatch fails the job; a tempdir-then-rename
layout never leaves a half-installed prefix) — into
`<data-dir>/runtime/node/` only when a managed node is absent, then
`npm install -g` into the managed prefix `<data-dir>/runtime/cli`.
The first bootstrap of each CLI is approval-gated at the `install`
step; later runs are verify-only. `cli.status` reports managed-prefix
+ PATH presence per CLI. Spawned shells get `<runtime>/node/bin` and
`<runtime>/cli/bin` prepended to PATH — your own node/CLI installs
keep working untouched.

## Operator mode — "Ask Remotease"

Start it from anywhere: **⌘K → Ask Remotease…**, the **Ask Remotease**
button on an empty Backlog or Activity page, or the installed app's
**Ask Remotease** shortcut (`/?view=terminal&ask=1`). Each opens Terminal
with Ask Remotease ticked and starts a local session with the selected
CLI; plain `sh` falls back to Claude Code. You can also tick the box
yourself in Terminal.

`POST /api/shells {cli, operator: true}` (the **Ask Remotease** checkbox
on the Terminal page) launches the CLI as a Remotease *operator*: you
describe the goal in plain English and the agent works out which
capabilities can do it. Local agent CLIs only — not combinable with
`vps_id` or `cli: "sh"` (both 400 `invalid_input`).

The CLI starts in an isolated per-session workspace
(`<data-dir>/operator/<ulid>/`, pruned after a day) holding a generated
**brief**: the operating rules (use only Remotease capabilities; ask for
approval on destructive steps; never handle secrets; stop and say so when
something is missing), a **catalog of every capability the agent may
call** (grouped by app, with `destructive` / `long-running` tags and the
capability's description), and the live inventory / apps / recent jobs.
Capabilities marked `human_only` are not listed and cannot be called by
an agent.

How each CLI is wired (verified against the installed CLIs, 2026-10-10):

| CLI | Brief | MCP | Locked to Remotease tools? |
|---|---|---|---|
| `claude` | `--append-system-prompt` | `--mcp-config` (workspace file, HTTP, per-shell token) + `--strict-mcp-config` | **Yes** — `--tools ""` switches the CLI's own tools off; `--allowedTools mcp__remotease`; `--setting-sources local` keeps your own CLAUDE.md and hooks out |
| `devin` | `.windsurf/rules/remotease.md` with `trigger: always_on` frontmatter | project `.devin/mcp_config.json` (HTTP, per-shell token); `.devin/config.json` pre-approves `mcp__remotease__*` | No: Devin keeps its own tools (they still ask), and it also loads your own rules (`~/.claude/CLAUDE.md`, Windsurf global rules, plugin `AGENTS.md`), which can't be switched off |
| `aider` | `--read` | None: Aider has no MCP client (checked in the 0.86.2 source), so it can't call Remotease capabilities | No |
| `codex` | `AGENTS.md` | `-c mcp_servers.remotease.url=…` (HTTP, per-shell token) for this session only; your `~/.codex/config.toml` is untouched | No: Codex keeps its own tools and asks before Remotease calls |
| `gemini` | `GEMINI.md` | project `.gemini/settings.json` (`httpUrl`, per-shell token, `trust: true`), `--allowed-mcp-server-names remotease`, `GEMINI_CLI_TRUST_WORKSPACE=true` | No: Gemini keeps its own tools |

**Per-shell token.** Each operator shell gets its own MCP endpoint,
`http://127.0.0.1:PORT/mcp/TOKEN`. The token is minted when the shell
opens, only reaches agent-visible capabilities, and is revoked when the
shell closes or exits; afterwards the endpoint answers 404. Every call is
audited as `agent:<shell id>`. The operator's own session token never
appears in the workspace or the CLI's arguments. (Aider gets no endpoint.)
A CLI with its own shell can still read
`~/.remotease/config.json`; see [approvals.md](approvals.md) for how
passkeys stop that token from approving destructive jobs.

**Filesystem sandbox (Linux).** `serve` launches operator CLIs through
`remotease sandbox-exec`, which applies a Landlock policy to itself and
then execs the CLI. The CLI and every process it starts can read the
system and your home directory **except** the data dir, `~/.remotease`,
`~/.ssh`, `~/.gnupg`, `~/.local/share/keyrings` and `~/.password-store`.
Its own workspace is writable and the managed CLI runtime is readable, and
its own login (`~/.claude`, `~/.config/devin`, …) keeps working. This needs
no root and no user namespaces. Where Landlock is unavailable the shell runs
as before and reports `sandboxed: false`. See
`crates/remotease-shell/src/sandbox.rs` and `docs/approvals.md`.

The launch response carries `operator: {mcp, restricted, sandboxed}` and the
Terminal page shows a badge — **Locked to Remotease tools**, **Guided ·
CLI keeps its own tools**, or **Guided only**. When a CLI cannot be
locked, Remotease cannot stop it using its own tools; the hard guarantee
is unchanged: every capability call goes through the registry (authz,
schema validation, approval gates, audit attributed `agent:<session>`).

The CLI runs under your own login/subscription — Remotease passes the
environment through and never sees those credentials. Operator mode is
interactive (you are present in the terminal); automated or unattended
use of a subscription CLI may be restricted by the provider's terms.

## Page-scoped Ask AI

Use the **Ask AI** button on a top-level Remotease page to open its
conversation. Each supported page has one saved Claude Code session and
workspace, restored when you return to that page or restart Remotease.
Opening the panel only loads the saved conversation; Claude starts only
after you send a message.

Every request runs in the foreground through the local Claude Code CLI.
Use a Claude.ai subscription login (`claude auth login`); page chat
requires `claude auth status` to report `claude.ai`. It does not use an
Anthropic API key or fall back to another API key, gateway, or cloud
provider. If the CLI is missing or the subscription login is unavailable,
Remotease reports an actionable error instead of starting a different
authentication mode.

Use **Stop generating** to end an active response. Remotease keeps any
partial response and marks it interrupted. Claude can call only
Remotease's MCP capabilities; existing authorization, human-only
restrictions, destructive-action approvals, and audit logging continue to
apply.

On Linux, Claude runs through Remotease's Landlock filesystem sandbox. The
page workspace is writable, while the Remotease data directory remains
inaccessible except for that workspace. Page chat refuses to start if the
kernel cannot enforce Landlock. Other platforms use their normal host
permissions; Remotease does not apply an equivalent filesystem sandbox there.

### The backlog — when Remotease can't do it

If no capability fits, the brief tells the agent to stop, say so, and
call `backlog.suggest {title, goal, why_missing, tried[], priority?}`.
Suggestions land on the **Backlog** page, where you mark them done or
dismiss them and **Export for the team** (Markdown, or JSON with
`"schema": "remotease.backlog/1"`). Nothing is sent anywhere
automatically; you download the file and send it yourself.

| Capability | Agent | Notes |
|---|---|---|
| `backlog.suggest` | ✅ | A repeat title (case-insensitive) bumps `seen` instead of adding a row |
| `backlog.list` | ✅ | So the agent can check before re-suggesting |
| `backlog.update` | ❌ `human_only` | `open → exported → done / wontfix` |
| `backlog.export` | ❌ `human_only` | Flips `open` rows to `exported` |

Agent text is untrusted. The store strips control characters, caps the
title at 120 characters and other fields at 2,000, and holds at most 500
entries. `backlog.suggest` refuses text that looks like a secret ref
(`kind:ULID`), a PEM block or a well-known API-token prefix. The
Markdown export escapes `<` and `>` and quotes free text, so nothing
renders as markup in the team's tools.

From a terminal: `remotease backlog list`, `remotease backlog export
[--format md|json] [--to FILE]` (the document goes to stdout without
`--to`), and `remotease backlog done | dismiss | reopen <id>`. The CLI acts
as you, so these work even though agents can't triage or export.

### The activity log — what the operator did

When the operator finishes a task it calls `audit.note {summary,
job_ids?[], outcome: done | partial | blocked}`. The note is attributed
to `agent:<session>`, and only jobs that the same session submitted are
linked; other ids are dropped. The **Activity** page shows these notes as
a timeline with "View job #N" links. Its **Every call** tab lists the
registry's own audit rows (who, capability, `ok` / `error:<code>`), so a
summary can always be checked against what actually ran. Audit rows hold
an input hash only, never the input.

`audit.list` is `human_only`, so the agent can write notes but never read
the log. Notes are sanitised, capped at 1,000 characters and pruned to the
newest 2,000. Secret-shaped text is refused, as with `backlog.suggest`.

## Remote agent shells

```bash
curl -s http://127.0.0.1:7480/api/shells \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"cli": "claude", "vps_id": 1, "cwd": "/srv/app"}'
# => {"id": "01J…"}   — the CLI runs on the box; same WS attach
```

With `vps_id` the shell runs **on the managed box** while the browser,
the pty, and the MCP bridge stay exactly where they were. The
transport is an external `ssh -tt` spawned under `portable-pty` — the
local pty IS the interactive channel, OpenSSH carries SIGWINCH to the
remote pty, so the WS bridge and the reaper work untouched. There is
no russh channel plumbing and no second remote-shell protocol.

### What `open_remote` does, in order

1. Resolves the host's `ssh` binary (`cli_not_installed` — 422 — when
   there is none; the box itself needs only sshd and a POSIX shell).
2. Loads the inventory row (unknown box → `not_found`/404), validates
   `ssh_user`, and requires a `key_ref` — `BatchMode=yes` makes a
   password prompt unanswerable, so key-only boxes are a hard
   requirement (`invalid_input`/400 otherwise).
3. `ssh.probe` — establishes the host-key pin on first contact and
   hard-fails on a pin change; `reachable: false` is the clean
   `vps_unreachable`/502 path.
4. `sys.keyfile.write` materializes the managed keyfile;
   `ssh.known_hosts` materializes the pinned host key into
   `keys/vps-<id>.known_hosts` — the **same code path `ssh.forward`
   uses** (one shared `materialize_known_hosts`, so the pin is
   byte-identical and `accept-new`/TOFU can never reach a spawned
   ssh).
5. Renders the context doc, then **mints the session's MCP token** —
   128-bit random, one live token per shell.
6. `ssh.exec` writes `~/.remotease/mcp.json` + `~/.remotease/context.md`
   on the box (bodies cross as base64 in single quotes). A failed
   bootstrap fails the open and revokes the token.
7. Spawns `ssh -tt` under the pty. The box-side `-R` port is a random
   pick in 40000–60000; a child that dies inside a 2s early-exit
   window (the case `ExitOnForwardFailure` exists for — a lost
   box-side `-R` bind) counts as a failed attempt, and **one** retry
   re-bootstraps `mcp.json` against a fresh draw.

### The spawned argv

```text
ssh -tt -i <managed-keyfile> \
    -o BatchMode=yes \
    -o StrictHostKeyChecking=yes \
    -o UserKnownHostsFile=<managed keys/vps-<id>.known_hosts> \
    -o GlobalKnownHostsFile=/dev/null \
    -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 \
    -R 127.0.0.1:<fwd>:127.0.0.1:<api_port> \
    -p <ssh_port> <user>@<host> '<remote command>'
```

Every field is a discrete argv element — nothing is a local shell
string — and the remote command is one argv element of single-quoted,
pre-validated text:

```text
cd '<cwd>' && env REMOTEASE_MCP_CONFIG="$HOME/.remotease/mcp.json" \
    REMOTEASE_CONTEXT="$HOME/.remotease/context.md" "<cli>" "<mcp args>"
```

`cwd` defaults to the SSH user's home (a bare `cd`); a value with a
quote or leading `-` is rejected rather than escaped. `user`,
catalog flag tokens, and the `$HOME`-prefixed paths are re-checked
against a fixed charset before they enter the command — nothing
caller-controlled reaches the remote shell raw.

### The MCP bridge — `POST /mcp/{token}`

The `-R` forward gives the box one loopback URL back into the
platform: the CLI's `~/.remotease/mcp.json` points at
`http://127.0.0.1:<fwd>/mcp/<token>`. On the API side the route sits
**outside the bearer surface** — the path segment is the whole
credential. A live token resolves to the shell's session and lazily
builds one `StreamableHttpService` per shell (rmcp streamable-HTTP),
whose `McpServer` runs every capability as
`Actor::Agent(<shell session id>)` — audit attribution is the shell's
own id, never a forged or server-chosen one. Unknown or revoked tokens
answer 404 without constructing a server.

The token lifecycle is the shell's: minted at open, revoked on
`DELETE /api/shells/{id}`, on reaper, and on every spawn-failure path.
Re-minting a shell kills its previous token — one live MCP URL per
shell.

### What the box holds — and never holds

The session-scoped MCP token inside `~/.remotease/mcp.json` is the
**only** credential that ever crosses to the box: usable only through
the `-R` loopback forward, dead the moment the shell closes. The box
never holds an SSH private key, never the platform bearer, never a
provider token — the same invariant as `ssh.forward`, with the
addition that even the credential that does cross is disposable.

### Error map

| Failure | HTTP | Code |
|---|---|---|
| Unknown `vps_id` | 404 | `not_found` |
| Box fails `ssh.probe` | 502 | `vps_unreachable` |
| No `key_ref` / unsafe `ssh_user` or `cwd` | 400 | `invalid_input` |
| No host `ssh` binary | 422 | `cli_not_installed` |
| Server has no MCP transport wired | 503 | `remote_not_configured` |
| Capability failure inside the open | that cap's own code/status | — |

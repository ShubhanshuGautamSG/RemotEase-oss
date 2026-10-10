# Remotease AI Operator — Design

Status: **proposal for review** (no code yet). Author: Claude Code session, 2026-10-10.

## 1. Intent

A user opens the **Terminal** page, picks their own subscription-backed
agent CLI (Claude Code, Devin, …), and states a goal in plain English.
The agent works out which Remotease capabilities can achieve it and
executes them. If the platform cannot do what is asked, the agent says so
and records a **backlog suggestion** the user can later export for the
Remotease team. Everything the agent did is summarized in a brief,
human-readable **activity log**.

Hard constraints:

- The user's CLI runs on **their** subscription/login. Remotease never
  sees, stores or proxies those credentials.
- The agent acts **only through Remotease capabilities** (MCP tools),
  with the existing approval gates, schema validation and audit.
- No secret material ever reaches the agent, the backlog or the activity log.

## 2. What exists today (verified in the repo)

| Area | State | Where |
|---|---|---|
| Local + remote agent shells over a PTY | ✅ `claude, devin, aider, codex, gemini, sh` | `crates/remotease-shell`, `docs/agent-shell.md` |
| Subscription login | ✅ PTY child inherits the parent env (`portable-pty` `CommandBuilder::new` copies `std::env::vars_os`), so `~/.claude` etc. are used as-is | `remotease-shell/src/pty.rs` |
| Capabilities as MCP tools | ✅ every non-`human_only` capability, as `Actor::Agent(<session>)`; destructive caps run as approval-gated jobs | `crates/remotease-mcp` |
| Remote agent → platform | ✅ per-shell disposable token over `-R` loopback forward, `POST /mcp/{token}` | `remotease-shell/src/remote.rs` |
| Audit | ⚠️ one row per call: `ts, actor, capability, input_hash, outcome` — hashes only, no reader | `remotease-registry/src/audit.rs`, migration `0001_init.sql` |
| Context for the agent | ⚠️ `context.md` is written and `REMOTEASE_CONTEXT` exported, but **no CLI reads that variable** | `remotease-shell/src/context.rs` |
| MCP config for the CLI | ⚠️ passed only to `claude` (`--mcp-config`) and `aider` (`--mcp-servers`); devin/codex/gemini get none | `remotease-shell/src/lib.rs` `spawn_args` |
| Backlog / suggestions | ❌ nothing | — |
| Human-readable activity log | ❌ nothing | — |

## 3. Gaps this design closes

1. The model never actually receives the platform context or operating rules.
2. Nothing stops the CLI from using its own shell/file tools instead of Remotease capabilities.
3. Non-claude CLIs cannot call capabilities at all.
4. No place to record "Remotease can't do this yet".
5. No readable record of what the agent did.

## 4. Design

### 4.1 Operator prompt + context injection

Generate an **operator brief** on every shell open (extends
`context::render`) containing:

- the operating rules (use only `remotease` MCP tools; never ask for or
  print secrets; ask before anything destructive — approval is enforced
  anyway; on a missing capability call `backlog.suggest`; after finishing
  call `audit.note`);
- a **capability catalog**: name, one-line purpose, flags
  (`destructive` / `long_running`), grouped by app — generated from
  `registry.list(Actor::Agent)` so it always matches reality;
- the existing inventory / apps / recent jobs sections.

Delivery per CLI (each row is **verified in milestone A before use** —
flags below are from documentation/knowledge, not yet tested here):

| CLI | Brief | MCP | Restrict to Remotease tools |
|---|---|---|---|
| claude | `--append-system-prompt-file` / `--append-system-prompt` | `--mcp-config` (exists) | `--allowedTools "mcp__remotease__*"` + disallow built-in shell/edit tools |
| aider | `--read <file>` | `--mcp-servers` (exists) | n/a — document the limitation |
| codex / gemini | project instruction file in an isolated cwd (`AGENTS.md` / `GEMINI.md`) | user-level `mcp add` (documented, not automated) | best effort |
| devin | TBD in milestone A | TBD | TBD |
| sh | none | none | none |

Where a CLI cannot be restricted, the Terminal page shows an
**"unrestricted CLI"** badge so the user knows Remotease cannot guarantee
the agent stayed inside the platform. Restriction is best effort at the
CLI layer; the hard guarantee remains the capability spine (registry
checks, approval gates, `human_only`).

### 4.2 New capabilities (platform app `agent.*`)

All write to the inventory DB; all are audited like any capability.

| Capability | Callable by | Purpose |
|---|---|---|
| `backlog.suggest {title, goal, why_missing, tried[], priority?}` | agent | Record a missing-capability suggestion. Dedupes on normalized title. |
| `backlog.list {status?}` | agent + human | Read the backlog (the agent checks it to avoid re-suggesting). |
| `backlog.update {id, status, note?}` | **human_only** | `open → exported → done / wontfix`. |
| `backlog.export {format: md\|json, ids?}` | **human_only** | Returns the export document; marks rows `exported`. |
| `audit.note {summary, job_ids?[], outcome}` | agent | One short plain-English summary of a finished task, linked to job ids and the session. |
| `audit.list {limit?, actor?}` | human_only | Joins `audit` rows with `audit_notes` for the Activity page. |

Storage — migration `0009_agent_backlog.sql`:

```sql
CREATE TABLE backlog (
  id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, session TEXT NOT NULL,
  title TEXT NOT NULL UNIQUE COLLATE NOCASE, goal TEXT NOT NULL,
  why_missing TEXT NOT NULL, tried TEXT NOT NULL,   -- JSON array of capability names
  priority TEXT, status TEXT NOT NULL DEFAULT 'open', note TEXT);
CREATE TABLE audit_notes (
  id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, session TEXT NOT NULL,
  summary TEXT NOT NULL, job_ids TEXT, outcome TEXT NOT NULL);
```

### 4.3 UI

- **Terminal**: "Ask Remotease" mode — preselects the operator brief +
  restrictions; shows the restriction badge.
- **Backlog** page: list, filter, edit status, **Export** (markdown/JSON
  download; JSON is stable for the dev team to ingest).
- **Activity** page: audit rows + agent notes, newest first, with
  filters by actor (human / agent:<session>) and links to job logs.

### 4.4 Flow

```text
user: "set up a staging box with codex and open a shell on it"
 └─ agent reads brief + catalog
     ├─ capabilities exist  → marketplace.* / clis.install / shells…
     │     destructive steps park for human approval (existing gates)
     │     → audit.note("Provisioned staging on Hetzner; installed codex", job_ids)
     └─ something missing   → tells the user, calls backlog.suggest(...)
```

## 5. Security guardrails

- **Agent output is untrusted.** Backlog/note text is stored as data,
  length-capped (title 120, fields 2 KB), control characters stripped, and
  escaped in both UI and exports (no markdown/HTML injection into the
  maintainers' tooling).
- **No secrets**: capability outputs already carry only opaque refs; the
  brief repeats this; `backlog.suggest` / `audit.note` reject strings that
  match secret-ref shapes (`kind:ulid`) or obvious tokens.
- **Rate limits** on `backlog.suggest` / `audit.note` via the existing
  limiter, so a looping agent cannot flood the DB.
- **Export is human-only and explicit.** Backlog text describes the
  user's own workflow and may be sensitive; nothing is transmitted
  anywhere by Remotease — the user downloads and sends it themselves.
- **Provider terms**: automated or unattended use of a subscription CLI
  may be restricted by the provider. The feature is interactive (the user
  is present in the terminal); document this and avoid headless modes.
- **`human_only`/approval gates are untouched** — the agent cannot
  approve its own destructive jobs.

## 6. Milestones

- **A — Launch plumbing** (smallest useful slice): operator brief
  generation, per-CLI delivery + tool restriction (verify each flag against
  the installed CLI and record results in `docs/agent-shell.md`),
  restriction badge in Terminal. Tests: brief renders catalog from the
  registry; argv golden tests per CLI; agent never sees `human_only` caps.
- **B — Backlog**: migration, `backlog.*` capabilities, Backlog page,
  export. Tests: dedupe, caps/limits, sanitisation, human_only gating,
  export format stability.
- **C — Activity log**: `audit.note`, `audit.list`, Activity page.
  Tests: note ↔ job linkage, attribution to `agent:<session>`.
- **D — Polish**: Fleet/Terminal entry points ("Ask Remotease"), docs,
  CLI (`remotease backlog export`), changelog.

## 7. Open questions

1. Which CLIs are in scope for restriction in v1 (claude only, or also codex/gemini)?
2. Should exports include an anonymised environment summary (counts of
   boxes/providers) to help the dev team, or only the user's text?
3. Keep suggestions forever, or let the user purge exported ones?
4. Do we want a `remotease backlog` CLI subcommand in M-B or later?

# Remotease — Platform & Milestone-1 Design

Date: 2026-10-01
Status: Approved (design)
Branch: `shubh/LBI-1`

## 1. Product intent

Remotease is a **single-binary, cross-platform (Windows / macOS / Linux) control plane for remote Linux boxes**, extensible by sub-apps and drivable by an embedded agentic shell. The user can manage VPSes entirely through natural language ("import my new box and harden it") or through the web UI — both execute the same code path.

Core theses:

- **Remote-execution-first.** Everything the platform does operates on remote Linux machines over SSH and provider HTTP APIs. The host OS only needs an SSH client, HTTPS, and a secrets store — which is what makes "never limited by the host OS" true.
- **One capability spine.** A single registry of typed operations is exposed three ways: web UI calls, MCP tools for the agent shell, and (later) host functions for Wasm plugins. Register once, available everywhere, uniformly authorized and audited.
- **Credential isolation.** Agents and apps trigger privileged actions via opaque secret *references*; key material never leaves the secrets service.
- **Audience:** personal dogfooding *and* a distributed product from day one — security and auditability are held to the distribution bar.
- License / open-vs-closed: **deferred** — the architecture must not depend on it.

## 2. Goals & non-goals

### Goals (platform, overall)

- Single downloadable binary per OS; no runtime dependencies; embedded web UI (PWA-installable).
- Capability registry as the single extension point for UI, agent, and plugin callers.
- Embedded agentic shell: run the user's own `claude` / `devin` CLI (their own subscription/auth) inside the app; the agent sees app/VPS state and can invoke capabilities — never credentials.
- External Wasm plugins (wasmtime) as the long-term sub-app mechanism.
- Local-first: all state and secrets on the user's machine; nothing phones home.
- Audit trail of every privileged action, tagged by actor (human or agent session).

### Milestone 1 goals (this spec's build scope)

- Core shell: binary, embedded SPA, HTTP/WS API, SQLite state.
- Services: `registry`, `secrets`, `ssh`, `jobs`, `inventory`, `web`, `mcp`.
- In-tree `vps` app: `vps.import`, `vps.probe`, `vps.harden`, `vps.profile.write` + UI.
- Agent shell: xterm.js terminal → PTY → user CLI (claude/aider/devin) with platform MCP attached.
- Golden path works end-to-end on Linux host: import box → dry-run harden → approve → verify → SSH profile written.

### Non-goals (later milestones, explicitly out of scope now)

- Wasm plugin host + external plugin SDK (the in-tree app boundary *proves* the interface first).
- VPS provider marketplace/search (provider adapter catalog).
- One-click VS Code remote-dev app (code-server install / Remote-SSH integration beyond writing the SSH profile).
- AI-CLI fleet manager app.
- Remote (on-VPS) agent shells; agent shell in M1 runs locally and requires the user's own CLI install + auth.
- Windows/macOS hosts fully verified (Rust stack chosen to make this cheap later; M1 CI targets Linux first).

## 3. Architecture

```
┌─ Frontends ──────────────────────────────────────┐
│  React SPA (embedded, served on localhost, PWA)  │
│  Agent shell: xterm.js ↔ PTY ↔ claude/devin CLI  │
│      ↔ platform MCP server                       │
└──────────────────┬───────────────────────────────┘
                   │
┌─ THE SPINE: capability registry ─────────────────┐
│  Typed ops: vps.import, vps.harden, ssh.exec,    │
│  inventory.list, secrets.get_ref, jobs.submit…   │
│  Every call: auth check → audit log → execute    │
└──┬───────────┬───────────┬───────────┬───────────┘
   │           │           │           │
┌──▼───┐  ┌────▼───┐  ┌────▼────┐  ┌───▼─────┐
│ssh   │  │secrets │  │jobs     │  │inventory│
│pool  │  │store   │  │runner   │  │+ state  │
│(russh)│  │(age)   │  │(durable)│  │(SQLite) │
└───────┘  └────────┘  └─────────┘  └─────────┘
                   ▲
┌─ Apps layer (in-tree now, Wasm later) ───────────┐
│  vps app: registers capabilities + routes + UI   │
│  module. Consumes services ONLY via registry.    │
└───────────────────────────────────────────────────┘
```

### Key properties

- **Registry is the only door.** UI handler, MCP tool, and future Wasm host function resolve to the same capability — same auth, audit, and behavior.
- **Secrets are sealed.** Capabilities take `secret_ref`s, never values. Only `ssh`/exec internals resolve refs to material, in-memory only.
- **Apps are tenants.** In-tree apps consume the registry API exactly as plugins will. No back door into service internals.
- **Boring, durable state.** SQLite for inventory/jobs/audit; age-encrypted file (or OS keychain via `keyring`) for secrets. No server DB, no cloud.

## 4. Components

| Component | Responsibility | Notable crates |
|---|---|---|
| `core` | Boot/config, service wiring, graceful shutdown, job drain | `clap`, `tokio` |
| `registry` | `Capability` trait (name, JSON-schema in/out, `requires` perms, `call(ctx,input)→output`); resolution for all callers | `schemars` / `serde_json` |
| `secrets` | Age-encrypted blob store; opaque refs (`{kind}:{ulid}`, e.g. `ssh_key:01J…`); in-memory resolution only | `age`, `keyring` (opt) |
| `ssh` | russh connection pool per inventory entry; `exec`/`upload`/`shell`; host-key verify; reconnect/backoff | `russh`, `russh-keys` |
| `jobs` | Durable async runner: queued→running→done/failed; streamed output; SQLite checkpoints; `dry_run`/`requires_approval` gates | `tokio`, `sqlx` |
| `inventory` | VPS entries, app-scoped store API, hardening status, host-key pin state | `sqlx` (SQLite) |
| `web` | axum: embedded SPA assets, `/api/*`, WS for job/log streaming | `axum`, `rust-embed` |
| `mcp` | MCP server; tools = registry capabilities (minus `human_only`) | `rmcp` |
| `shell` | xterm.js frontend ↔ `portable-pty` backend; spawns user's CLI with env pointing at platform MCP + generated context doc | `portable-pty` |
| `vps` app | `vps.import`, `vps.probe`, `vps.harden`, `vps.profile.write`; UI routes | — |

### The `vps` app boundary

The app registers its capabilities with the registry and serves UI under `/apps/vps/`. It receives a `PlatformCtx` (registry handle + app-scoped store) — nothing else. It cannot resolve secrets or open sockets itself; `ssh.exec` is a capability call like any other. This is the contract Wasm plugins will later satisfy.

## 5. Capability model

```text
Capability {
  name: "vps.harden",
  input_schema, output_schema,           // JSON Schema
  requires: ["ssh.exec", "jobs.submit"], // permission flags checked at call time
  flags: { destructive: true, human_only: false, long_running: true },
  call(ctx, input) -> Result<output, CapabilityError>
}
```

- **Actors**: `human` (UI session, localhost-authenticated) or `agent:<id>` (MCP session). `human_only` capabilities (e.g., final destructive confirmation) reject agent actors.
- **Audit**: every call writes `{ts, actor, capability, input_hash, outcome}` — input is hashed, not stored raw (inputs can contain refs; never store secrets).
- **Approval gate**: `destructive` calls submitted as jobs pause at defined checkpoints; both UI and agent receive a pending-approval artifact. Human approval resumes the job.

## 6. Data model (SQLite)

- `vps(id, name, provider, ip, ssh_port, ssh_user, key_ref, host_key_fp, status, created_at)`
- `secrets_meta(ref, kind, created_at)` — values in the age blob, not SQLite
- `jobs(id, capability, state, checkpoint, log_ref, actor, requires_approval, created_at, updated_at)`
- `audit(id, ts, actor, capability, input_hash, outcome)`
- `app_kv(app_id, key, value)` — scoped app store

## 7. Data flows

### 7.1 Golden path: import → harden → profile

1. `vps.import(ip, root_password)` → probe via `ssh.exec` (uname/distro/ports) → inventory entry → password stored under a `password:<ulid>` ref (never persisted plaintext, never echoed back).
2. `vps.harden(vps_id, dry_run?)` → job: generate ed25519 keypair → private half to secrets (`ssh_key:<ulid>` ref) → root SSH → execute **hardening recipe** (declarative, versioned, checksummed): create `deploy` sudo user, install pubkey, UFW default-deny+allow-SSH, fail2ban, unattended-upgrades → **verify** second connection with new key *before* disabling root/password login → checkpoint pause for approval on destructive steps.
3. `vps.profile.write(vps_id)` → emits `~/.ssh/config` Include block `Host remotease-<name>` pointing at the key path — user's own `ssh`/VS Code Remote-SSH works unchanged.
4. Agent parity: identical calls via MCP; identical gates; audit tags `agent:<id>`.

### 7.2 Agent shell session

`shell.open` → spawn PTY → bootstrap context file (inventory summary, installed apps, recent jobs — no secrets) → launch user's CLI (claude/aider/devin) with MCP config pointing at local server → agent calls capabilities as tools → destructive ops return "requires human approval" until the human confirms in UI.

### 7.3 Hardening recipe

Versioned YAML: ordered steps `{name, check, run, verify, destructive?}`. Same document drives dry-run preview (UI shows commands), execution, and audit text. Recipes are data, not code — testable via golden files.

## 8. Security model

- Secrets: age-encrypted at rest; refs are opaque; UI/MCP never receive secret material; memory-only resolution inside `ssh`/exec.
- Lockout rule: never disable an old access path before the new one is verified from a second connection.
- Host-key pinning in inventory; MITM change = hard fail + surface to user.
- Local API bound to localhost; UI session token; MCP server on a scoped local socket/token.
- Audit table is append-only; destructive actions always attributable to an actor.
- No telemetry, no phoning home — stated invariant in docs.

## 9. Error handling

- Typed per-service errors (`SshError`, `SecretsError`, …) → `AppError`; capability responses `{code, message, retriable}`.
- Failed jobs retain checkpoint + logs; retry resumes.
- Harden aborts and reports (does not strand the box) if post-verify fails.
- Graceful shutdown drains jobs; restart resumes durable jobs.

## 10. Testing

- Unit: secrets round-trip, recipe parser, registry auth, schema validation.
- Integration: real russh path against a throwaway SSH server container (docker); harden recipe verified against a fresh Ubuntu container with SSH.
- Golden tests: recipe definitions ↔ rendered command lists ↔ audit text.
- Contract tests: UI call and MCP call produce identical capability invocation.
- E2E (M1): scripted flow on a containerized "VPS" — import → dry-run → approve → verify → profile written.

## 11. Repo & tech layout

```text
remotease/
  Cargo.toml            # workspace
  crates/
    remotease-core/     # binary, boot, wiring
    remotease-registry/ # capability spine
    remotease-secrets/
    remotease-ssh/
    remotease-jobs/
    remotease-inventory/
    remotease-web/      # axum + embedded UI
    remotease-mcp/
    remotease-shell/    # pty + context bootstrap
    apps/
      remotease-app-vps/
  ui/                   # React SPA (Vite), embedded via rust-embed
  docs/superpowers/specs/
```

Toolchain: Rust stable, tokio, axum, sqlx+SQLite, russh, age, portable-pty, rmcp, schemars. UI: React + Vite + xterm.js. CI: fmt/clippy/tests on Linux; cross-compile matrix added post-M1.

## 12. Milestones

- **M1 (this spec):** core + `vps` app + agent shell; Linux host; golden path E2E.
- **M2:** Wasm plugin host (wasmtime) + plugin SDK; migrate `vps` app interface unchanged; Windows/macOS builds.
- **M3:** provider marketplace app (adapter catalog + price comparison + provision-via-keys).
- **M4:** remote-dev app (code-server install / Remote-SSH one-click).
- **M5:** AI-CLI fleet manager; remote agent shells on VPS; Tauri desktop shell if distribution demands it.

## 13. Open questions (deferred, not blocking M1)

- Open source vs closed (architecture is licensing-agnostic).
- Tauri GUI shell vs browser-PWA (browser-first chosen; revisit at distribution).
- Secrets backend: age file (M1) vs OS keychain (post-M1 hardening).
- Marketplace data freshness strategy (scraping vs provider APIs vs curated dataset) — M3 problem.

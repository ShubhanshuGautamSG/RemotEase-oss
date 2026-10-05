# M5 — AI-CLI fleet manager + remote agent shells

Spec §12: "AI-CLI fleet manager; remote agent shells on VPS; Tauri desktop shell
if distribution demands it." Tauri stays deferred (distribution trigger, spec's
own condition). Two deliverables, one PR on `shubh/LBI-5`:

1. **`clis` app** — per-box install/detect/upgrade/remove of agentic CLIs
   (claude-code, codex, gemini-cli, aider), modelled on `dev.*`.
2. **Remote agent shells** — `POST /api/shells{vps_id}` spawns the CLI **on the
   box** with a live MCP bridge back to the platform.

## Architecture decisions (settled, not open)

- **Remote shell = external `ssh -tt` under `portable-pty`** — reuses the whole
  `PtySession`/WS-bridge/reaper stack untouched (SIGWINCH propagates through
  OpenSSH to the remote pty). No russh channel plumbing; the spawned `ssh`
  carries `-i <managed keyfile>`, `StrictHostKeyChecking=yes` +
  `UserKnownHostsFile` + `GlobalKnownHostsFile=/dev/null` (the M4 pin pattern),
  `BatchMode=yes`, `ExitOnForwardFailure=yes`, and
  `-R 127.0.0.1:<fwd>:127.0.0.1:<api_port>`.
- **MCP over HTTP through the `-R` forward.** rmcp 3.5 ships
  `transport::streamable_http_server`; axum mounts
  `POST /mcp/<token>` served by one `McpServer` per remote session. The token is
  a per-session random 128-bit id minted at open, revoked at close — the box
  never holds a platform credential (the URL lives in the remote
  `~/.remotease/mcp.json`, session-scoped and loopback-only on the box).
- **Key material + host key reach the box the same way as `ssh.forward`:** the
  managed keyfile via `sys.keyfile.write`, the pinned known_hosts via a new
  `ssh.known_hosts` cap extracted from `SshForwardCapability::call`'s
  materialization block (forward keeps using it — one code path, no dup).
- **Remote bootstrap via `ssh.exec`:** write `~/.remotease/mcp.json` +
  `~/.remotease/context.md` on the box, then spawn
  `cd <cwd> && env REMOTEASE_MCP_CONFIG=… <cli> <mcp-args>` — no per-tool
  special cases beyond `spawn_args`, which gains `gemini`/`codex` entries only
  if their CLIs document MCP flags.
- **Fleet app is registry-only** like `dev`: `clis.list/install/upgrade/remove`
  are caps + durable jobs; shell opening is a platform surface
  (`POST /api/shells` extended), not a cap — `CallCtx` can't reach
  `ShellManager` and shouldn't. Wasm twin `clis_plugin` mirrors the four caps.
- **CLI catalog:** claude-code, codex, gemini-cli (npm, on a managed node
  toolchain installed to `~/.remotease/node` when absent), aider (pip/uv). Each
  tool is a data row {name, probe_cmd, version_cmd, install, upgrade, remove,
  requires} — pure text, generated like `install_script`.
- **No Tauri, no tmux persistence** — session dies with the connection, documented.

## Tasks

1. `ssh.known_hosts{vps_id} → {path}` cap: extract the probe→pin→
   `sys.managed_file.write(keys/vps-<id>.known_hosts)` block from
   `SshForwardCapability::call` into a shared fn; forward + shell both call it.
2. `remotease-mcp` HTTP transport: `StreamableHttpService` + a
   `McpTokens` registry (`mint(shell_id)→token`, `resolve(token)→session_id`,
   `revoke`) — token→`Actor::Agent(session_id)` so audit attribution is the
   shell's own id.
3. `remotease-web`: mount `POST /mcp/{token}` (token-validated, 404
   otherwise) into the axum app — it sits inside the existing auth surface so
   the `-R` forward needn't reach any new port.
4. `remotease-shell`: `open_remote(vps_id, cli, cwd)` — registry-invokes
   `ssh.probe`/`sys.keyfile.write`/`ssh.known_hosts`/`ssh.exec`, mints the MCP
   token, builds the `ssh -tt -R …` argv + remote command, spawns via
   `PtySession`, registers the token for revocation on close/reap. Bound the
   forward port pick (random in 40000–60000, one retry) and fail clean when
   the host has no `ssh` binary.
5. `remotease-web`: `OpenShellBody.vps_id` — present → `open_remote`
   (`cwd` becomes a remote path, default the SSH user's home).
6. `remotease-app-clis` core: catalog + `clis.list` (probe + persist
   `app_kv` scope `clis` row `{tools:[{name,version}]}`) +
   `clis.install`/`clis.upgrade` (long_running jobs) + `clis.remove`
   (destructive, parks at `remove` before remote rm).
7. `clis_plugin` wasm twin (required_caps = exact call surface) +
   `REMOTEASE_CLIS_AS_PLUGIN=1` boot switch, mirroring `dev_plugin`.
8. `remotease-core`: register the app + its required platform caps; e2e —
   remote shell golden path against docker sshd (open → pty round-trip →
   resize → remote MCP `tools/list` round-trip through the forward → close →
   token revoked) + clis.list/install through the scripted server.
9. UI: Fleet page — box picker, per-tool status grid
   (installed/version/install/upgrade/remove actions, uninstall gated like
   dev), "open shell" → existing terminal view with `vps_id` on the POST.
10. Docs (`docs/clis.md`, `docs/agent-shell.md` remote section) + ledger.

## Invariants

- The box sees a session-scoped MCP token only — never an SSH key, never a
  provider token, never the platform bearer.
- `ssh -tt` argv is discrete args everywhere; the remote command is
  single-quoted and only interpolates pre-validated values.
- Host-key pin is identical to forwards — `accept-new` never reaches a
  spawned ssh.
- Every destructive fleet op parks at its checkpoint before the first
  remote `rm`.
- `cargo fmt --check`, `clippy --workspace --all-targets -D warnings`,
  `cargo test --workspace`, wasm guest build, `vitest` — all green.

# Getting started with Remotease

Remotease is a single-binary control plane for remote Linux boxes: it
keeps your inventory, secrets, and durable jobs on your machine, serves
a loopback web UI, and exposes every capability three ways — the UI,
agent CLIs over MCP, and Wasm plugins. Nothing it does requires an
account or leaves localhost.

## Install

### Prebuilt binary

Release artifacts (per-OS binary tarballs and desktop bundles) come
from `.github/workflows/release.yml` — or package one locally with
`scripts/package.sh`.
Unzip and put `remotease` on your PATH.

### Build from source

```bash
# Linux: the OS-keychain secrets backend needs libdbus dev files once
sudo apt-get install -y libdbus-1-dev pkg-config

# Node.js 20.19+/22.12+ — the UI is embedded into the binary, so build it first
# (otherwise the app serves a "UI build pending" placeholder page)
(cd ui && npm ci && npm run build)
cargo build --release -p remotease-core --bin remotease
# the binary lands at target/release/remotease
```

### Desktop app

`remotease-desktop` is a Tauri shell around the same `remotease serve`:
it finds (or bundles) the binary, spawns it, seeds the session token
into the window, and adds a tray icon. Same UI, same data dir — no new
API surface. See [docs/desktop.md](desktop.md).

## First run

```bash
remotease serve --print-token  # start the app and print the sign-in token
# session token: <token>
# listening on http://127.0.0.1:7480
```

The API binds `127.0.0.1` only — `serve` refuses a non-loopback bind.
Every `/api/*` call except `/api/health` and `/api/version`, and every
`/ws/*` upgrade, needs the bearer session token,
which is generated on first run and stored in
`<data-dir>/config.json` (`~/.remotease/` by default).

Open `http://127.0.0.1:7480`, paste the printed token once, and it stays
in `localStorage` (`remotease.session_token`) — never in URLs or logs.
**Sign out** clears the stored token; the token itself doesn't change.

On a fresh install — empty inventory, no linked provider — a
three-step, skippable wizard offers "Link a provider" or "Import a VPS"
before landing on a page. Once you have one box or one provider the app
goes straight to Inventory.

## The tour

| Page | What it does |
|---|---|
| **Inventory** | Your managed boxes and their status |
| **Import** | Add a server you already own — IP, SSH port, optional name, root password (sealed under a ref, never persisted); key-only SSH only after `vps.harden` |
| **Marketplace** | Search provider catalogs (DigitalOcean, Hetzner, Vultr, Linode, Oracle Cloud Always Free), link an API token, provision as a job — plan rows carry a `stale` flag when their catalog is older than its TTL, see [docs/marketplace.md](marketplace.md) |
| **Dev** | One-click code-server on a box through a loopback SSH forward — see [docs/dev.md](dev.md) |
| **Fleet** | Install/manage agent CLIs (claude-code, codex, gemini-cli) across boxes — see [docs/clis.md](clis.md); give a box's git access to GitHub — see [docs/github-setup.md](github-setup.md) |
| **Local VMs** | Run a ready-to-use desktop VM on this computer with QEMU — see [docs/localvm.md](localvm.md) |
| **Activity** | A plain-words log of what Remotease (or its operator) did for you |
| **Backlog** | Things you asked for that Remotease can't do yet |
| **Jobs** | Every durable job: states, live log, the approval gate |
| **Terminal** | An agentic shell — spawn your own agent CLI locally or on a managed VPS — see [docs/agent-shell.md](agent-shell.md) |
| **Plugins** | Installed Wasm plugins, their `required_caps`, and consent — see [docs/plugins.md](plugins.md) |

## Approvals and jobs

Destructive capabilities never run inline: they run as durable jobs
that pause at `awaiting` on a gated step until a human approves from
the Jobs page (`POST /api/jobs/{id}/approve`). Job logs stream live
over WebSocket — the browser mints a single-use, 30-second ticket via
`POST /api/ws-ticket` so the session token never enters a WS URL.
Rebooting mid-job is safe: in-flight rows are marked `interrupted` at
the next boot with their checkpoint intact, ready to re-run.

## The agentic shell

The Terminal page spawns your own agent CLI — your subscription, your
auth — either locally or over SSH on a managed box. If a CLI is missing,
`cli.bootstrap` installs it as an approval-gated job: it downloads a
pinned, SHA256-verified standalone Node.js into `<data-dir>/runtime/`
and npm-installs the CLI into a managed prefix that only gets prepended
to spawned shells' PATH. `cli.status` reports what's already there.
Spawned CLIs reach the platform through `remotease mcp` (the capability
spine over MCP stdio); remote shells attach over `POST /mcp/{token}`
with session-scoped tokens. Agent-actor calls pass the identical
approval gates — and `human_only` capabilities (like `plugin.consent`)
refuse them.

## Configuration

`<data-dir>/config.json`, created on first run:

| Key | Default | Meaning |
|---|---|---|
| `bind` | `127.0.0.1:7480` | Listen address — must stay loopback |
| `data_dir` | `~/.remotease` | Where inventory, secrets, jobs, plugins live (`--data-dir` overrides) |
| `session_token` | generated | The UI/API bearer token; `--print-token` prints it |
| `secrets.backend` | `auto` | `auto` / `keychain` / `file` — where the master passphrase lives (env: `REMOTEASE_SECRETS_BACKEND`) |
| `remotease.rate_limit_per_sec`, `remotease.rate_limit_burst` | `30` / `60` | Per-actor, per-capability token bucket; only `rate_limit_per_sec: 0` disables |
| `telemetry.enabled` | `false` | Opt-in, local-only event sink — see [docs/telemetry.md](telemetry.md) |

What's inside the data dir: `remotease.db` (inventory, jobs, plugin
consents), `secrets/` (age-encrypted store), `job-logs/`, `plugins/`
(installed `.wasm`), `runtime/` (managed Node/CLI installs), and
`telemetry/` only when telemetry is enabled.

## Where to next

- [docs/plugins.md](plugins.md) — installing plugins, the consent model, authoring
- [docs/marketplace.md](marketplace.md) — link → search → provision → cleanup
- [docs/agent-shell.md](agent-shell.md) — the shell model and CLI attach
- [docs/troubleshooting.md](troubleshooting.md) — token, consent, jobs, bootstrap, keychain fixes

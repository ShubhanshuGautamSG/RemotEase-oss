# Remotease Premium CLI — M13 Design

Date: 2026-10-06
Status: Approved (design) — user picked "commands + full TUI dashboard" scope
Branch: `shubh/LBI-13` (stacked on `shubh/LBI-12` tip)

## 1. Intent

Remotease today is usable headless only in fragments: `remotease plugins`
subcommands, `update`, `mcp`, `serve`. Everything else — importing a VPS,
provisioning from the marketplace, driving remote-dev, managing the AI-CLI
fleet, watching and approving jobs, running shells — requires the web UI
(a browser, hence effectively a GUI host).

This milestone makes the **same `remotease` binary a complete, premium CLI**
so the entire platform can be operated on GUI-less hosts (servers, SSH
sessions, containers, CI). The bar is the UX standard of premium OSS CLIs
(`gh`, `railway`, `flyctl`, `k9s`, `lazydocker`): styled output, real
tables, spinners and live job streaming, interactive wizards for multi-step
flows, `-o json` on every command, graceful non-TTY degradation, shell
completions, and a full-screen ratatui dashboard for browsing state.

## 2. Goals / non-goals

### Goals

- **GUI parity**: every section of the UI nav (Inventory, Import,
  Marketplace, Dev, Fleet, Plugins, Local VMs, Jobs, Terminal) has a
  complete command surface.
- **Single binary**: no new binary; `remotease` gains the command tree.
- **Two transport modes**: bridged to a running `remotease serve` over the
  loopback API as the human actor (default — the same durable job runner,
  approval gates, and audit trail the UI drives); or local fallback that
  opens the platform directly, the same way `remotease mcp` already does.
- **Premium output**: themed colors/glyphs, `comfy-table` tables, indicatif
  spinners/progress, dialoguer prompts/wizards; `--json` (`-o json|yaml`)
  everywhere for scripting.
- **Interactive wizards**: vps import, marketplace provision, provider
  credential add, plugin consent — prompt for missing args only when TTY;
  non-TTY requires flags.
- **TUI dashboard** `remotease dash`: ratatui panes for Inventory / Jobs /
  VMs / Plugins / Providers, live-polling, keyboard navigation, job
  approval and VM start/stop from the keyboard.
- **Remote shell**: `remotease ssh <vps>` interactive session and
  `remotease exec <vps> <cmd>` one-shot via `ssh.exec`.
- **Shell completions**: `remotease completions <bash|zsh|fish|powershell>`.
- **Escape hatch**: `remotease cap <name> [--input <json>]` invokes any
  registered capability — the same guarantee that the registry is the one
  extension point.

### Non-goals

- Windows/macOS TUI verification (code is cross-platform via crossterm;
  only Linux is e2e-tested this milestone).
- A second binary / remote control plane over WAN — the API is loopback
  only and stays that way; `ssh` into the host and run the CLI there.
- Editing config files through the CLI beyond `config show`/`config path`
  (config stays file-edited).
- VNC rendering in the terminal — `vm console` prints the endpoint URL and
  auth ticket instructions; the GUI stays the VM display surface.
- Long-running `remotease serve` as a daemon/service manager — out of
  scope; serve stays a foreground process.

## 3. Architecture

```
remotease <cmd>  ──┬─ bridged ──>  remotease serve (loopback HTTP+WS,
                   │               bearer session token, Actor::Human)
                   │               jobs land in serve's durable runner
                   └─ --local ──>  open_platform() in-process
                                   (read ops + local plugin ops;
                                   job-submitting ops warn that their
                                   runner is this process)
```

**New crate `crates/remotease-cli`** — everything the command surface
needs:

- `cli/` — the clap command tree (moved out of `remotease-core`'s
  `main.rs`, which shrinks to bootstrap + delegate).
- `client.rs` — `ApiClient` generalized from the existing
  `plugins search` client: `GET /api/health` probe, `POST /api/cap/{name}`,
  `GET /api/jobs*`, `POST /api/shells`, `POST /api/ws-ticket`, and
  `tokio-tungstenite` WS for `/ws/jobs/{id}` (live job watch) and
  `/ws/shells/{id}` (terminal bridge).
- `output/` — theme (colors, glyphs, borders), table builder,
  spinner/progress wrappers, `--json` serialization, error renderer with
  hints (`remotease serve not running — start it or pass --local`).
- `prompt.rs` — dialoguer wrappers (Input/Password/Confirm/Select) that
  hard-fail with "flag required" on non-TTY.
- `transport.rs` — `Transport` enum: `Bridged(ApiClient)` |
  `Local(Platform)`; `resolve()` probes serve then falls back per flag.
- `commands/` — one module per domain (below).
- `tui/` — the ratatui dashboard (below).

`remotease-core` keeps `main.rs` as the binary entry: it moves `Platform`
/`open_platform` into `remotease-core::platform` (shared by `serve`,
`mcp`, and the cli crate's local mode) and delegates command dispatch to
`remotease_cli::run()`. No new binary target.

### Locked decisions

- **Bridged by default, `--local` opt-out.** Job-submitting capabilities
  (`plugin.install`, `market.provision`, `vps.harden`, `clis.install`,
  `localvm.deploy`, `dev.setup`) always prefer a running serve so their
  durable jobs appear on the Jobs page/CLI. With `--local` and no serve,
  they run against an in-process job runner with a printed warning —
  the same honesty `remotease mcp` shows.
- **Approvals are interactive for humans.** When a submitted job parks in
  `awaiting` state, the CLI prompts `Approve? [y/N]` (TTY) and calls
  `POST /api/jobs/{id}/approve`; `--yes` skips the prompt; non-TTY prints
  `remotease jobs approve <id>` instead of prompting.
- **Secrets never echo.** `provider add`, `vps import`, `secrets put`
  read credentials via hidden prompts or stdin; CLI never prints token
  material; `--json` output redacts any field named `*token*`,
  `*password*`, `*secret*`, `*key*` that is not already a `SecretRef`.
- **Output discipline.** Data → stdout, chrome (spinners, progress,
  wizard prompts) → stderr; piping always yields clean data. Honors
  `NO_COLOR`, `TERM=dumb`, non-TTY → plain ASCII, no ANSI.
- **`remotease ssh <vps>`** writes/refreshes the managed SSH profile via
  `vps.profile.write` then execs the system `ssh` against it (the managed
  config already carries the right key/host-key pinning). If no `ssh`
  binary exists, falls back to a russh interactive session (the same
  client stack `ssh.exec` uses).
- **TUI requires a bridged serve** (it lives on `/api` + `/ws` polling);
  with no serve, `dash` exits with the styled "start remotease serve"
  hint rather than silently degrading.
- **Golden `--help`**. Every command ships `long_help` with examples;
  `remotease` bare prints the styled command overview (not raw clap
  usage), matching the premium-tool convention.

### Command tree

```
remotease                       # styled overview + hints
remotease serve|mcp|version|update|completions      # (existing, restyled)
remotease status                # build info, serve health, counts
remotease init                  # onboarding wizard: secrets backend,
                                # first provider token, first VPS import
remotease dash                  # ratatui TUI

remotease hosts list|show|import|probe|harden|profile|exec|set-status
remotease providers list|add|remove|status|sync|plans
remotease market search|provision|destroy|wait
remotease dev status|setup|open|close|uninstall
remotease fleet list|status|install|upgrade|remove   # AI CLIs (clis.*, cli.*)
remotease plugins list|search|install|update|outdated|
                keygen|sign|trust|consent|revoke      # extends existing
remotease vm list|detect|deploy|start|stop|status|destroy|console
remotease jobs list|show|watch|approve|log
remotease secrets put|list
remotease ssh <vps>             # interactive session
remotease exec <vps> <cmd>      # one-shot ssh.exec
remotease cap <name> [--input <json>]  # registry escape hatch
remotease config show|path
```

Global flags: `--json`/`-o <table|json|yaml|plain>`, `--no-color`,
`--local`, `--data-dir`, `--config`, `-y/--yes`, `-q/--quiet`, `-v`.

## 4. TUI (`remotease dash`)

ratatui + crossterm full-screen app, bridged to serve.

- **Header**: `remotease ‹ver›`, serve bind, health dot, data-dir.
- **Nav** (left rail or tab bar): Dashboard · Hosts · Jobs · Providers ·
  Plugins · VMs.
- **Panes**: each section a bordered `Table` with themed headers; Jobs
  pane streams via `/ws/jobs` + polls; detail modal on Enter.
- **Keys**: `Tab`/`1-6` switch, `j/k`/arrows navigate, `Enter` detail,
  `a` approve (confirm modal), `s`/`x` start/stop VM, `r` refresh,
  `/` filter, `?` help modal, `q`/Esc quit.
- **Refresh**: jobs 2 s, lists 5 s; a `●` indicator shows poll freshness;
  serve disconnect → red banner + auto-retry, never a crash.
- Colors come from the same `output::theme` the CLI uses so the two
  surfaces look like one product.

## 5. Testing

- **Unit**: theme/TTY fallbacks, table render (golden strings), arg→cap-
  input mapping, secret redaction in `--json` mode.
- **Integration** (`remotease-cli/tests` driving `env!("CARGO_BIN_EXE_
  remotease")` + a fixture `remotease serve` on a temp data-dir):
  `hosts list`/`show`, `jobs list|approve`, `plugins` flows end-to-end,
  non-TTY `--json` output shape, approval prompt + `--yes` skip,
  bridged-vs-local fallback, `dash` startup/smoke via a PTY or headless
  render test (ratatui `TestBackend`).
- **Manual/E2E**: run serve + exercise every nav section's CLI
  equivalent on this VM; screenshots of `dash` for the PR.

## 6. Dependencies added

`comfy-table`, `dialoguer`, `indicatif`, `owo-colors`, `ratatui`,
`crossterm`, `clap_complete`, `tokio-tungstenite` (workspace already has
it), `serde_yaml` (for `-o yaml`). All runtime deps of the cli crate —
no new proc-macro or build-time machinery.

## 7. Guardrails

- Never print secrets/tokens/key material; `--json` redacts by field
  name; wizard credential prompts are hidden-input.
- Loopback-only bridge is preserved; the CLI never binds or forwards.
- Destructive caps (`market.destroy`, `provider.delete`, `vm.destroy`,
  `plugins revoke`, `clis.remove`, `dev.uninstall`) always confirm
  interactively unless `--yes`; they keep their existing approval gates
  (the CLI prompt is *in addition to*, not a replacement for, the job
  `awaiting` gate).
- No `.github/workflows/` edits — CI wiring stays parked at `docs/`.
- Existing `plugins`/`update`/`mcp`/`serve` behavior stays
  byte-compatible for scripts (JSON modes unchanged in shape).
- Job-watch deadline behavior preserved from the existing `wait_job`
  (~7 min wall clock for staging jobs).

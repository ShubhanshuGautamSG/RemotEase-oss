# The `remotease` CLI

Every screen of the Remotease web UI has a command-line face. The same
`remotease` binary that runs `serve`, `mcp`, and `update` carries a full
command tree for managing hosts, providers, marketplace plans, remote
development, the AI-CLI fleet, plugins, local VMs, jobs, and secrets —
usable on machines with no display at all.

## How it talks to the platform

The CLI **bridges to a running `remotease serve`** whenever one's
reachable on the configured `bind` (loopback only — a non-loopback bind
refuses to bridge). Everything then happens server-side, identical to
what the UI does. When no serve answers, commands fall back to **local
mode**: they open the same data-dir stores directly and run in-process.
Force it with `--local`.

Two surfaces are bridge-only by nature:

- `remotease shell` — the PTY lives inside `serve`.
- `remotease dash` — the TUI dashboard polls the API.

Registry commands (`plugins search|outdated|install <id>|update`) stage
server-side catalog jobs, so they also require the running serve.

## Global flags

| Flag | Effect |
|---|---|
| `--data-dir <path>` | Override the data directory |
| `--config <path>` | Override the config file (default `<data-dir>/config.json`) |
| `-o table\|json\|yaml\|plain` | Output format |
| `--json` | Shorthand for `-o json` |
| `--no-color` | No ANSI color (`NO_COLOR` and `TERM=dumb` also work) |
| `-q`, `--quiet` | Suppress chrome (spinners/notes) — data still prints |
| `-y`, `--yes` | Auto-answer every prompt, including job approval checkpoints |
| `-v` | Verbose stderr diagnostics (repeatable) |
| `--local` | Skip the serve probe; run against the data dir directly |
| `--print-token` | With `serve`: print the UI session token on start (`remotease token show` prints it any time) |

**Piping rules:** `--json`, `--yaml`, and `plain` never emit color or
spinners, and secret-bearing fields (`*token*`, `*password*`,
`*secret*`) are redacted — refs (`*_ref`), public keys, and host-key
fingerprints are not secrets and stay visible. Data goes to stdout;
progress chrome goes to stderr.

## Command map

### Getting started

```
remotease                  styled overview + quickstart
remotease init             first-run wizard (import a host / link a provider / deploy a VM)
remotease status           platform health + counts (incl. whether approvals need a passkey)
remotease config show      effective config (session token redacted)
remotease config path      resolved config file location
remotease completions bash zsh|fish|powershell|elvish
```

### Hosts — the Inventory page

```
remotease hosts list                     every managed box
remotease hosts show <vps>               one row, full detail
remotease hosts import                   wizard: ip → name → port → password
remotease hosts import --ip 1.2.3.4 --name web1
remotease hosts import --ip 1.2.3.4 --user ubuntu --key-file ~/.ssh/key.pem   # key-only boxes (cloud images)
remotease hosts probe <vps>              reachability + OS + ssh handshake
remotease hosts harden <vps>             job: non-root user, key auth, approval checkpoint
remotease hosts harden <vps> --dry-run   preview the plan, change nothing
remotease hosts profile <vps>            write the managed ~/.ssh/config entry
remotease hosts exec <vps> <cmd>         run a command over platform SSH
remotease hosts set-status <vps> <s>     imported|reachable|hardened|unreachable|destroyed
remotease ssh <vps>                      interactive ssh via the managed profile
remotease exec <vps> <cmd>               shorthand for hosts exec
```

`<vps>` accepts either the inventory id or the host's name.

### Providers & marketplace

```
remotease providers list                 linked/unlinked providers
remotease providers add <id>             link: --token-file, env var, or hidden prompt
remotease providers remove <id>          unlink (confirms)
remotease providers plans                the catalog
remotease providers status               same list, service status
remotease market search                  every plan across providers
remotease market search --provider hetzner --max-vcpus 4 --max-price 20
remotease market provision               wizard: provider → plan → region → name
remotease market provision --provider hetzner --plan cx22 --region fsn1 --name web1
remotease market destroy <vps>           teardown (confirm; job)
remotease market wait <vps>              poll until provisioned
```

Provider API tokens come from `--token-file`, the
`REMOTEASE_<PROVIDER>_TOKEN` env var, or a hidden prompt — never echoed.

### Remote development

```
remotease dev status                     dev.state — tunnel/ssh-readiness per host
remotease dev setup <vps>                install remotease-dev on the box (job)
remotease dev open <vps>                 open the workspace tunnel
remotease dev ssh <vps>                  ssh into the workspace
remotease dev close <vps>                close the tunnel
remotease dev uninstall <vps>            remove remotease-dev (confirms)
```

### AI CLI fleet — the Agents page

```
remotease fleet list                     which agent CLIs are on which boxes
remotease fleet status                   same, as a service view
remotease fleet install <vps> <cli>      install claude-code|codex|gemini-cli|aider (job)
remotease fleet upgrade <vps> <cli>
remotease fleet remove <vps> <cli>       (confirms)
```

### Plugins — the Plugins page

```
remotease plugins list                   installed plugins + consent state
remotease plugins search [query]         browse the signed catalog
remotease plugins outdated               updates + drift report
remotease plugins install <path.wasm>    install a local plugin file
remotease plugins install <id>           stage a catalog plugin (job; serve required)
remotease plugins update <id>            stage the catalog's newest version (job)
remotease plugins consent <id>           review + grant a plugin's requested caps
remotease plugins revoke <id>            deactivate without a restart
remotease plugins keygen --out key.pem   publisher signing keypair
remotease plugins sign plugin.wasm --publisher acme --key key.pem
remotease plugins trust add|list|remove  trusted-publisher keystore
```

Consent shows the exact capability set before asking — `plugin.consent`
is a human-only capability, so a script must pass `-y` deliberately.

### Local VMs

```
remotease vm list                        every VM record + live state
remotease vm detect                      what this host can run (QEMU/libvirt)
remotease vm deploy                      wizard/flags: name, cpus, memory, disk, image
remotease vm start|stop <name>
remotease vm status <name>
remotease vm destroy <name>              (confirms)
remotease vm console <name>              prints the VNC endpoint (no terminal rendering)
```

### Jobs — the Jobs page

```
remotease jobs list                      live jobs + the last hour's finished ones
remotease jobs list --all                the full history
remotease jobs show <id>                 one job, full detail
remotease jobs watch <id>                stream the log, approve checkpoints live
remotease jobs approve <id>              release a parked checkpoint
remotease jobs log <id>                  raw log lines
```

Every command that submits a job (`harden`, `provision`, `setup`,
`install`, `destroy`, …) follows the same flow: **submit → stream the
log → pause at `awaiting` checkpoints → approve → resume**. With `-y`
checkpoints auto-approve with a warning; on a non-TTY the command stops
and prints the `jobs approve <id>` to run. Jobs that can't finish within
7 minutes exit with a hint to keep watching via `jobs watch`.

### Operations — backup, token, retention

```
remotease backup out.tar.gz [--no-key]   DB snapshot + sealed secrets (+ master key unless --no-key); safe while serve runs
remotease restore out.tar.gz [--force]   restore into the data dir (stop serve first; the archive is verified first, a failure changes nothing, old files kept as *.pre-restore)
remotease token rotate                   new session token written to config.json; restart serve to apply
remotease config show                    includes job log retention (remotease.job_log_retention_days, default 90, 0 = forever)
```

The UI's Jobs page has the same operations: **Download backup** (never
includes the master key, so a leaked token can't dump credentials) and
**Rotate session token** (applies live, ends every other session; asks for
your passkey once one is enrolled). Restore is CLI-only on purpose.
`config.json` — and so the session token — is never part of a backup.

### Secrets

```
remotease secrets put password           hidden prompt → returns an opaque ref
remotease secrets put key --file key.pem
remotease secrets put password --stdin < secret
remotease secrets new-key web            generate an SSH keypair; prints pubkey + ref
remotease secrets list                   refs + kind + created-at (metadata only)
```

Secret material is never printed — only opaque `ref`s flow between
commands.

### Agent shells — bridge-only

```
remotease shell                          local `sh` under a managed PTY
remotease shell --cli claude             a claude-code session
remotease shell --vps web1 --cli aider   remote shell on a managed box
remotease shell --vps web1 --cwd /srv/app
remotease shell list                     live sessions
remotease shell close <id>               kill a session
```

Inside a shell, **Ctrl-]** detaches — the remote process keeps running
(reattach via the UI or `shell close`).

### `remotease dash` — the TUI

```
remotease dash
```

A k9s-style pane dashboard over the bridged API:

| | |
|---|---|
| `Tab`, `1`–`6` | switch pane: Dashboard · Hosts · Jobs · Providers · Plugins · VMs |
| `j`/`k`, `↑`/`↓`, `g`/`G` | move |
| `Enter` | detail pane for the selected row |
| `a` | approve the selected awaiting job |
| `s` / `x` | start / stop the selected VM |
| `/` | filter rows (`Esc` clears) |
| `r` | refresh now (jobs poll 2s, lists 5s) |
| `?` | help · `q` quit |

The dashboard is bridge-only — start `remotease serve` first. A dead
serve shows a red banner and retries; `r` forces an immediate poll.

### Raw capability access

```
remotease cap                            every capability the registry exposes
remotease cap ssh.exec --describe        the cap's input/output schema
remotease cap ssh.exec --input '{"vps_id":1,"cmd":"uptime"}'
remotease cap x --input @params.json     read the payload from a file
remotease cap x --input - < params.json  or stdin
```

If a capability returns `{"job_id": N}` the CLI automatically streams
the job to completion (same submit→watch→approve flow).

## Error shape

Failures print `error: <message>` to stderr plus a `hint:` when there's
an obvious next step (e.g. start `remotease serve`, run `jobs approve`).
Exit codes: `0` success, `1` any failure — `hosts exec` additionally
propagates the remote command's exit code.

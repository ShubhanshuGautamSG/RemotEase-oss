# Agentic-CLI fleet manager: install and run agent CLIs on any managed box

The `clis` app tracks the agentic CLIs on each managed VPS — which are
installed, at what version — and installs, upgrades, or removes them as
durable jobs: `clis.list` probes a box, `clis.install`/`clis.upgrade`
run the generated install script on it, and `clis.remove` tears a tool
down behind an approval gate. Opening an interactive shell on the box
is a separate platform surface — see
[agent-shell.md](agent-shell.md#remote-agent-shells).

The app also ships as a wasm guest twin (`clis_plugin.wasm`); set
`REMOTEASE_CLIS_AS_PLUGIN=1` to run `clis.*` from the plugin instead of
the in-tree registration (see [plugins.md](plugins.md)).

Every example below is a capability call on the loopback API; the Fleet
page in the web UI drives the same calls.

```bash
remotease token show             # prints the bearer session token
TOKEN=...
```

## The catalog

The catalog is data, not code — each tool is one row of
`{name, binary, probe_cmd, version_cmd, install, upgrade, remove,
requires}` and the script generators splice the fragments under a
shared prelude. Adding a CLI is a catalog entry, not a new code path.

| Catalog `name` | Binary | Installed via | Prerequisite |
|---|---|---|---|
| `claude-code` | `claude` | `npm i -g @anthropic-ai/claude-code` | node (managed if absent) |
| `codex` | `codex` | `npm i -g @openai/codex` | node (managed if absent) |
| `gemini-cli` | `gemini` | `npm i -g @google/gemini-cli` | node (managed if absent) |
| `aider` | `aider` | `uv tool install aider-chat`, else `pip --user` | uv or python3+pip on the box |

npm tools install under the managed prefix `$HOME/.remotease/npm`
(binaries land in `…/npm/bin`); aider follows uv/`pip --user` convention
(`~/.local/bin`). Every generated script opens with a PATH prelude —
managed node, managed npm prefix, `~/.local/bin`, then the system PATH —
so a managed install wins over a stray system copy and tools the box
already has still resolve.

### The managed node toolchain

npm tools carry `requires: node`. When no `node` answers on the box's
PATH, the install script bootstraps the pinned LTS (`NODE_VERSION`,
currently v22.x) into `~/.remotease/node` — downloaded **on the box**
over the pinned `nodejs.org` dist URL (`curl`, then `wget` on failure;
`uname -m` picks x64/arm64, anything else fails). A box's own node is
used as-is — Remotease never shadows a working toolchain, and nothing
is ever downloaded host-side. There is no managed python: aider needs
uv or python3+pip already on the box.

## Probe — `clis.list`

```bash
curl -s http://127.0.0.1:7480/api/cap/clis.list \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"vps_id": 1}}'
# => {"tools":[{"name":"claude-code","installed":true,"version":"2.0.1"},
#              {"name":"codex","installed":false,"version":null}, …]}
```

`clis.list` checks the inventory row (an unknown box fails fast),
probes reachability (`ssh.probe` — an unreachable box is
`invalid_input`, and **no row is written**, so the last honest probe
survives), then runs one `ssh.exec` carrying the generated composite
probe script — base64'd onto bash's stdin, one `name⇥version` line per
catalog tool, always exit 0. An installed tool whose version command
prints nothing reports `installed: true, version: null` — distinct
from absent. The parsed record lands in `app_kv` scope `clis` via
`inventory.clis.set` before the reply, so `inventory.clis.get` always
agrees with what a caller just saw.

## Install / upgrade — `clis.install` / `clis.upgrade`

```bash
curl -s http://127.0.0.1:7480/api/cap/clis.install \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"vps_id": 1, "tool": "claude-code"}}'
# => {"job_id": 12}
```

Both are durable `long_running` jobs — an npm/pip fetch can take
minutes — and **not** approval-gated: they install software the caller
explicitly named and spend or destroy nothing. The job re-checks the
inventory row (a box removed between submit and run fails cleanly),
probes reachability, runs the generated script on the box (dependency
bootstrap → the catalog's install/upgrade fragment → a hard verify: a
script that exits 0 without the binary on PATH lied), then runs a
single-tool re-probe and merges the observed state into the stored
`clis` row — a sibling tool's entry survives a one-tool change.
`clis.upgrade` is the same job shape; its script fragment targets the
latest release (`<pkg>@latest`, `uv tool upgrade`, `pip --upgrade`).

## Remove — `clis.remove`

```bash
curl -s http://127.0.0.1:7480/api/cap/clis.remove \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"vps_id": 1, "tool": "aider"}}'
# => {"job_id": 13}  — parks at the "remove" approval gate
```

`clis.remove` is `destructive` + `long_running` + `requires_approval`:
the job parks at the `remove` checkpoint **before any remote `rm`
runs** — same gate shape as `dev.uninstall`. Approving in the Jobs UI
(or `POST /api/jobs/{id}/approve`) releases it. Past the gate the job
runs the generated teardown script (best-effort and always exit 0 —
the tool's remove fragment is already guarded: package-manager
uninstall when the manager exists, then `rm -f` of the managed-prefix
binary), re-probes the one tool, then rewrites the stored row to what
the box reports. A binary outside the managed prefix that survives the
teardown stays recorded — with its fresh version — because the row
only ever describes observed remote reality. A teardown that fails
leaves the row untouched.

## Capability reference

| Capability | Purpose | Flags |
|---|---|---|
| `clis.list` | Probe every catalog tool on the box; persist the `clis` row | — |
| `clis.install` | Install a catalog CLI as a durable job | `long_running` — not gated |
| `clis.upgrade` | Move a catalog CLI to the latest release | `long_running` — not gated |
| `clis.remove` | Teardown job, approval-gated at `remove` | `destructive`, `long_running` |

Every capability call runs through the registry's `ssh.*` /
`inventory.vps.*` / `inventory.clis.*` primitives — the same hop a wasm
plugin's `cap_call` takes, so native and guest produce identical audit
and behavior. The wasm twin (`REMOTEASE_CLIS_AS_PLUGIN=1`) provides the
identical surface; its `required_caps` is exactly what it calls:
`ssh.exec`, `ssh.probe`, `inventory.vps.get`, `inventory.clis.get`,
`inventory.clis.set`. Its `clis.remove` manifest declares
`gated_steps: ["remove"]`, so the guest parks at the same approval
gate as the native job's `destructive_steps`.

## The Fleet page

The web UI's Fleet page drives the same surface: pick a box, see the
per-tool status grid from `clis.list` (installed / version), run
install / upgrade / remove — remove opens the approval-gated job like
any destructive op — and open a remote agent shell straight onto the
box (`POST /api/shells` with `vps_id`; see
[agent-shell.md](agent-shell.md#remote-agent-shells)).

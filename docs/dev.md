# Remote dev: one-click code-server on any managed box

The `dev` app turns a managed VPS into a remote dev environment:
`dev.setup` installs code-server on the box as a durable job, `dev.open`
hands you a `http://127.0.0.1:<port>` URL through a managed SSH local
forward, `dev.remote_ssh` emits a `vscode://` deep link for native VS
Code Remote-SSH, and `dev.uninstall` tears it all down behind an
approval gate.

The app also ships as a wasm guest twin (`dev_plugin.wasm`); set
`REMOTEASE_DEV_AS_PLUGIN=1` to run `dev.*` from the plugin instead of
the in-tree registration (see [plugins.md](plugins.md)).

Every example below is a capability call on the loopback API; the Dev
page in the web UI drives the same calls.

```bash
remotease --print-token          # prints the bearer session token
TOKEN=...
```

## Install — `dev.setup`

```bash
curl -s http://127.0.0.1:7480/api/cap/dev.setup \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"vps_id": 1, "workspace": "/srv/app"}}'
# => {"job_id": 9}
```

`dev.setup` is a durable job (`long_running`) but **not** approval-gated
— it installs software you explicitly asked for and spends or destroys
nothing. The job probes the box (`ssh.probe` — an unreachable box fails
fast as `invalid_input`), reads `uname -m` to pick the release arch
(`x86_64`→amd64, `aarch64`→arm64, anything else rejected), then runs the
generated install script over `ssh.exec`. The script crosses the wire as
a base64 payload piped to `bash`'s stdin — never raw shell text. A
failure anywhere past the inventory lookup still records a
`status:"failed"` install row so `dev.status` shows the attempt.

What it installs, and where — all under the ssh user's home:

| Path | What |
|---|---|
| `~/.local/lib/code-server-<ver>-linux-<arch>/` | The extracted release |
| `~/.local/bin/code-server` | Symlink into the release |
| `~/.local/share/remotease-dev/` | Run dir: tarball staging, pidfile, log |
| `/etc/systemd/system/remotease-code-server.service` | Systemd unit (systemd path only) |

The code-server tarball is **downloaded on the box** as the ssh user
(`curl`, falling back to `wget`) — Remotease never fetches it host-side.
The pinned release lives in `CODE_SERVER_VERSION`; an override is
possible but deliberately awkward (see *`release_url` override* below).

Service supervision picks one of two paths:

- **systemd** (default): the unit runs `User=<ssh_user>` with
  `ExecStart=$HOME/.local/bin/code-server --bind-addr 127.0.0.1:8080
  --auth none`, `Restart=on-failure`. Root writes it directly; non-root
  uses `sudo -n`. `systemctl --user` is deliberately avoided — it fails
  over SSH without a lingering logind session.
- **nohup fallback**: boxes without systemd, or without root/`sudo -n`,
  get `~/.local/share/remotease-dev/run-code-server.sh` under `nohup`
  with a pidfile.

Verification is `pgrep` on the port (hard check) plus a
`curl http://127.0.0.1:8080/healthz` probe that is best-effort — a fresh
box may still be booting the service, so a missed healthz logs but does
not fail the job. The row lands `status:"installed"` with the version
actually installed.

## Why there is no password — the loopback security model

code-server runs `--bind-addr 127.0.0.1:8080 --auth none`: it listens on
the box's loopback only and is reachable exclusively through the
managed SSH local forward, which itself needs the box's managed deploy
key (`key_ref` materialized to a 0600 keyfile under Remotease's managed
dir — only its *path* reaches the spawned `ssh` argv, never in replies
or logs). No public listener, no web login, no second credential to
manage or leak. A password-only box (no `key_ref`) is refused —
provisioned/imported Remotease boxes are key-only anyway.

## Open — `dev.open` / `dev.close` / `dev.remote_ssh`

```bash
curl -s http://127.0.0.1:7480/api/cap/dev.open \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"vps_id": 1}}'
# => {"url": "http://127.0.0.1:52114/?folder=%2Fsrv%2Fapp", "local_port": 52114}
```

`dev.open` requires an `installed` row (`invalid_input` otherwise — a
tunnel to a port nothing serves is a dead URL) and opens — or reuses —
the managed `ssh.forward` tunnel `127.0.0.1:<local> →
127.0.0.1:8080` on the box. The spawned command is the platform's own
`ssh` binary:

```text
ssh -i <managed-keyfile> -o StrictHostKeyChecking=yes \
    -o UserKnownHostsFile=<managed-known-hosts> \
    -o GlobalKnownHostsFile=/dev/null \
    -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 \
    -N -L 127.0.0.1:<L>:127.0.0.1:8080 -p <port> <user>@<host>
```

Every field is a discrete argv arg — nothing is a shell string. The
managed known_hosts file pins the same host key `russh` verified on
first connect (`ssh.probe` records the OpenSSH public-key line in
inventory at that point, so `ssh.forward` can write the file without
ever re-trusting): `accept-new` would let a swapped host key sail
through where the pool hard-fails. If no key line is pinned yet the cap
runs one `verify_probe` connect to capture it, and fails `invalid_input`
when even that leaves none. The forward runs outside a job deliberately:
a loopback tunnel mutates no remote state and destroys nothing (unlike
the job-scoped `provider.*` lifecycle caps). Forwards are bounded —
`MAX_FORWARDS = 64`, one per `(vps_id, remote_port)`, a dead child
respawns on next open — and are reaped on shutdown. An explicit
`workspace` input wins; otherwise the install row's stored workspace
lands URL-encoded as `?folder=`.

`dev.close{vps_id}` stops the box's dev forward (`{stopped}` —
idempotent, `0` is a clean answer).

`dev.remote_ssh{vps_id, workspace?}` is the alternate door for native VS
Code users: it writes the box's ssh_config profile (idempotent
`vps.profile.write`, alias `remotease-<name>`) and returns
`vscode://vscode-remote/ssh-remote+<alias>` — plus `/<workspace>` when
given. It works on a box that never ran `dev.setup` — Remote-SSH needs
SSH access, not code-server.

```bash
curl -s http://127.0.0.1:7480/api/cap/dev.remote_ssh \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"vps_id": 1, "workspace": "srv/app"}}'
# => {"alias":"remotease-web-1","url":"vscode://vscode-remote/ssh-remote+remotease-web-1/srv/app"}
```

`dev.status{vps_id}` reports `{install, running, listening, forward}` —
the install row, a live best-effort `pgrep`/`healthz` probe (a dead box
reads `running:false`, never an error), and the live forward's
`{local_port, url}` read via `ssh.forward_status` — a zero-side-effect
lookup that opens nothing.

**Host requirement:** the forward needs an `ssh` client on `PATH` —
OpenSSH ships inbox on Windows, macOS, and Linux, so no install is
needed on any of the three.

## Uninstall — `dev.uninstall`

```bash
curl -s http://127.0.0.1:7480/api/cap/dev.uninstall \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"vps_id": 1}}'
# => {"job_id": 11}  — parks at the "uninstall" approval gate
```

`dev.uninstall` is `destructive` and `long_running`: it removes
software and state, so it runs as a durable job that parks at the
`uninstall` checkpoint **before any remote `rm` runs** — same gate
shape as `market.destroy`. Approving in the Jobs UI (or
`POST /api/jobs/{id}/approve`) releases it. Past the gate the job runs
the generated teardown script (best-effort, always exits 0: stop/disable
the unit if present, kill the pidfile pid, sweep stray code-server
processes on the port, remove `~/.local/lib/code-server-*`, the
`~/.local/bin` symlink, the unit file, and the run dir), stops the box's
forwards best-effort, then removes the `inventory.dev` row — last, so
the row only disappears after the remote state it describes does.

## `release_url` override (advanced)

`dev.setup` accepts `release_url` to install something other than the
pinned release — intended for tests and diagnostics, not routine use.
It must be an `https://` URL ending in `.tar.gz`; anything else is
`invalid_input`. A `file://` URL (a tarball already staged on the box)
is accepted only when the platform runs with
`REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL=1` — a test-rig escape hatch, off
by default. The wasm twin has no `file://` path at all — reading a
host-side file requires platform IO a plugin doesn't have — so the gate
is a deliberate native/wasm asymmetry. The install record's `version`
field reflects the override, not the pin.

## Capability reference

| Capability | Purpose | Flags |
|---|---|---|
| `dev.setup` | Install code-server on the box | `long_running` — durable job, not gated |
| `dev.status` | Install row + live probe + forward | read |
| `dev.open` | Open/reuse the loopback tunnel, return URL | — |
| `dev.close` | Stop the box's dev forward | — |
| `dev.remote_ssh` | ssh_config profile + `vscode://` deep link | — |
| `dev.uninstall` | Teardown job, approval-gated at `uninstall` | `destructive`, `long_running` |

The wasm twin (`REMOTEASE_DEV_AS_PLUGIN=1`) provides the identical
surface; its `required_caps` is exactly what it calls:
`ssh.exec`, `ssh.probe`, `ssh.forward`, `ssh.forward_status`,
`ssh.forward_stop`, `inventory.vps.get`,
`inventory.dev.get`, `inventory.dev.set`, `inventory.dev.remove`,
`vps.profile.write`.

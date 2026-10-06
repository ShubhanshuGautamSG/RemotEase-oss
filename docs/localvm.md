# Local VMs: one-click GUI VMs on this host

The `localvm` app deploys a lightweight graphical VM on the machine
Remotease runs on — QEMU under the hood, a predefined spec so Deploy is
literally one click, and an in-browser console so nothing else needs
installing on your side.

The app is native-only (no wasm twin): its work *is* spawning and
controlling host hypervisor processes, which no plugin primitive can or
should expose. The `localvm.*` names are still reserved on the registry
so no plugin may shadow them.

Every example below is a capability call on the loopback API; the Local
VMs page in the web UI drives the same calls.

```bash
remotease --print-token          # prints the bearer session token
TOKEN=...
```

## What you get — the predefined spec

`localvm.deploy` with `{}` launches:

- **Image**: TinyCore Pure64 — a ~40 MiB live ISO that boots straight to
  a graphical desktop (flwm + wbar). The URL and sha256 are pinned in
  the app; the image is fetched once into a sha256-keyed cache under
  `<data-dir>/localvm/images/` and verified on every deploy.
- **CPU/RAM/disk**: 2 vCPU, 2 GiB RAM, an 8 GiB sparse qcow2 data disk.
- **Networking**: QEMU user-mode NAT — outbound works out of the box;
  inbound SSH is forwarded from a loopback host port
  (`127.0.0.1:<free>` → guest :22).
- **Display**: VNC on `127.0.0.1:5900+<display>` (first free display),
  reached in the browser through the ticket-authenticated
  `/ws/localvm/<name>/vnc` WebSocket proxy — or with any native VNC
  viewer.
- **Acceleration**: KVM when `/dev/kvm` is usable, TCG emulation
  otherwise (slower, still works).

Every field can be overridden in the deploy input (`name`, `cpus`,
`memory_mb`, `disk_gb`, `image_url`, `image_sha256`, `image_kind`) —
the UI exposes them under *Advanced*.

## Detect — `localvm.detect`

```bash
curl -s http://127.0.0.1:7480/api/cap/localvm.detect \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {}}'
# => {"available": true, "qemu_bin": "/usr/bin/qemu-system-x86_64",
#     "qemu_img_bin": "/usr/bin/qemu-img", "accel": "kvm",
#     "arch": "x86_64", "defaults": {...}, "hint": null}
```

`available:false` comes with a `hint` naming the package to install
(`qemu-system-x86` + `qemu-utils` on Debian/Ubuntu).

## Deploy — `localvm.deploy`

```bash
curl -s http://127.0.0.1:7480/api/cap/localvm.deploy \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {}}'
# => {"job_id": 2}
```

A durable (`long_running`) job, **not** approval-gated — deploying
spends only local disk/CPU you explicitly asked for and destroys
nothing. Steps: `detect` → `fetch` (image into the cache,
sha256-verified, ≤2 GiB) → `disk` (qcow2 create) → `launch` (free VNC
display + free SSH host port allocated) → `record` (the VM row lands in
`app_kv` scope `localvm`). A failure anywhere removes the VM's partial
state dir and record — a half-made VM never lingers.

## Lifecycle — `list` / `status` / `start` / `stop` / `console`

```bash
curl -s http://127.0.0.1:7480/api/cap/localvm.list \
  -H "Authorization: Bearer $TOKEN" -d '{"input": {}}' \
  -H 'Content-Type: application/json'
# => {"vms": [{"name": "desktop", "state": "running", "vnc_port": 5900,
#      "ssh_port": 36053, ...}]}
```

`state` is live: `query-status` over the VM's QMP socket, `stopped`
when the QEMU pid is dead, `unknown` when the pid is alive but QMP
doesn't answer.

- `localvm.stop{name, force:false}` — `system_powerdown` (ACPI);
  `force:true` is an instant QMP `quit`.
- `localvm.start{name}` — relaunches a stopped VM, keeping its disk and
  record (ports are re-allocated if now taken).
- `localvm.console{name}` — the connection card:
  `{vnc_url: "vnc://127.0.0.1:5900", ws_url: "/ws/localvm/desktop/vnc",
    ssh_hint: "ssh -p 36053 <user>@127.0.0.1", ...}`

### The browser console

`/ws/localvm/<name>/vnc` is a WebSocket→TCP bridge to the VM's VNC
listener, behind the same single-use `?ticket=` auth as every other
`/ws/*` route (`POST /api/ws-ticket`). The UI's Console button opens a
noVNC session on it; upgrades are refused (404) when the VM doesn't
exist or isn't running.

## Destroy — `localvm.destroy`

```bash
curl -s http://127.0.0.1:7480/api/cap/localvm.destroy \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"input": {"name": "desktop"}}'
# => {"job_id": 3}
```

The only destructive capability — `destructive` + `human_only`, so an
agent can't even queue it. The job powers the guest off (best-effort
forced quit), then **parks at the `destroy` checkpoint for approval**
before deleting the state dir and record. Approve in the UI's job view
or `POST /api/jobs/<id>/approve`.

## Layout and env seams

```
<data-dir>/localvm/
  images/<sha256>          # shared, verified image cache
  vms/<name>/              # 0700 — one dir per VM
    data.qcow2             # sparse data disk
    qemu.pid  qmp.sock  serial.log
```

For tests and unusual hosts:

| env | effect |
|---|---|
| `REMOTEASE_LOCALVM_QEMU_BIN` | override the `qemu-system-<arch>` binary |
| `REMOTEASE_LOCALVM_QEMU_IMG_BIN` | override `qemu-img` |
| `REMOTEASE_LOCALVM_ACCEL` | force `kvm`/`tcg` |
| `REMOTEASE_LOCALVM_ALLOW_FILE_IMAGE=1` | allow `file:`/absolute-path `image_url` (production images are https-only) |

## Notes

- The default TinyCore guest has no SSH server inside — the `ssh_port`
  forward exists for disk-image kinds (`image_kind:"qcow2"|"raw"`) that
  ship one. The console is the way in for the default desktop.
- Nothing binds non-loopback: VNC, the SSH forward, and the WS proxy
  are all `127.0.0.1` only.
- A Remotease restart doesn't resurrect stopped VMs — `probe_state`
  reads the pidfile/QMP live, so a QEMU that died shows `stopped` and
  `localvm.start` brings it back.

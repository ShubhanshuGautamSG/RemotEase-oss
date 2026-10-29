# Unmanaged-VM Discovery/Onboard + Stale Inventory Cleanup Design

Date: 2026-10-29
Status: Approved
Branch: TBD (new worktree at plan time)

## 1. Intent

Two related gaps in VM/VPS inventory management:

- `Vms.tsx` only lists VMs RemotEase itself deployed (`localvm.list`,
  `VmRecord`s in the `localvm` KV scope) plus a loopback-IP heuristic for
  "onboarded local" `vps` rows. A `qemu-system-*` process a user started
  by hand on the same host is invisible to RemotEase — it isn't
  discovered, isn't shown, and can't be brought under management without
  the user separately knowing it exists and manually filling `Import.tsx`.
- `Inventory.tsx` shows every `vps` row forever, including boxes stuck
  `Unreachable` or already `Destroyed` (`crates/remotease-inventory/src/vps.rs`
  `VpsStatus`). There is no delete path for a `vps` row at all — `set_status`
  only flips the enum; the row and its secret refs (`key_ref`/`password_ref`)
  live in the database permanently. Users accumulate dead rows they can't
  clear.

This spec covers (a) discovering QEMU processes on the local host that
RemotEase didn't launch, with a one-click adopt action, and (b) a one-click
delete for `vps` rows (and orphaned local `VmRecord`s) once they're
confirmed unreachable or already destroyed.

Note: `docs/superpowers/specs/2026-10-25-vm-onboarding-and-gh-runner-utility-design.md`
explicitly cut "hypervisor-native VM enumeration" as YAGNI, keeping
onboarding as "point `Import.tsx` at a known SSH host." This spec
deliberately reopens that cut, narrowed to the case that's now concretely
requested: discovering QEMU processes on the local host (not VirtualBox,
VMware, libvirt domains, or remote Fleet boxes).

## 2. Scope

**In scope:**

- Local-host-only discovery of `qemu-system-*` processes that are not the
  QEMU process of any known `VmRecord` (self-deployed) or any onboarded
  local `vps` row. Implemented as a process scan (`/proc` on Linux, `ps`
  fallback elsewhere — same pattern as `host.rs::process_cmdline`), not a
  libvirt/VBoxManage/vmrun integration.
- Best-effort parsing of each discovered process's argv for `-name`,
  `-m`/memory, `-smp`/cpus, `-drive file=…`, and a `hostfwd=tcp::<port>-:22`
  rule, so the UI can show *something* useful even for a process RemotEase
  never launched. Fields that can't be parsed are shown as "unknown," never
  guessed.
- A new "Unmanaged VMs" section on `Vms.tsx` listing discovered processes,
  each with a one-click **Adopt** action.
- Adopt creates a `VmRecord` with a new `origin: Adopted` marker (vs.
  today's implicit `Native`), pid-sourced instead of launch-sourced. An
  Adopted record intentionally has reduced capability vs. a Native one —
  see §3.
- A `delete_vps` method on `Inventory` (new — none exists today) and a
  **Clean up** action on `Inventory.tsx`, enabled only for rows currently
  `Unreachable` or `Destroyed`. Cleanup re-probes once synchronously
  immediately before deleting (catches a transient network blip) and, on
  confirmed-still-unreachable, deletes the row and its `key_ref`/
  `password_ref` secrets (`SecretStore::delete`).
- The equivalent for local inventory: a **Clean up** action on any
  `Vms.tsx` row (Native or Adopted) whose process is confirmed gone
  (`probe_state` == `"stopped"` with no live pid) — deletes the `VmRecord`.
  This already has a delete path (`Host::delete_record`); the gap is only
  the UI entry point plus a re-probe-before-delete safety check.

**Out of scope (deliberate YAGNI cuts):**

- Discovery of VirtualBox/VMware/libvirt-defined guests, or any discovery
  across remote Fleet boxes via SSH. Only local `qemu-system-*` processes.
- Making an Adopted VM fully equivalent to a Native one. RemotEase never
  launched it, so it doesn't know the image URL/sha256, the VNC password,
  or any disk-recreate parameters. An Adopted record supports: show in
  list, best-effort parsed metadata, **Stop** (SIGTERM/SIGKILL via pid,
  reusing `Host::terminate`), and **Clean up** (untrack, optionally kill
  first if still running). It does **not** support VNC console access,
  QMP control, or **Start** after a stop — those need launch parameters
  RemotEase never had. The UI must visibly mark Adopted rows as
  limited-capability, not silently disable buttons.
- Any new "staleness" heuristic beyond the `VpsStatus` enum already
  tracked (`Unreachable`/`Destroyed`). No new `last_probed_at` column, no
  age-based auto-flagging. A row becomes cleanup-eligible exactly when its
  current stored status says so — the existing `vps.probe` capability
  (`crates/remotease-app-vps/src/import.rs`) is the only staleness signal,
  unchanged.
- Auto-cleanup / scheduled sweeps. Every cleanup is a single explicit user
  click, never automatic or batched ("clean up all").
- Bulk-select cleanup (multi-row delete in one action). One row at a time.

## 3. Discovery + Adopt (`localvm` app)

### Discovery

New `Host::discover_unmanaged(&self, ctx) -> Vec<DiscoveredVm>`
(`crates/apps/remotease-app-localvm/src/host.rs`):

1. List `qemu-system-*` processes on the host (`/proc/*/cmdline` scan on
   Linux; `ps -axo pid,command` fallback elsewhere — mirrors
   `process_cmdline`'s existing per-platform split).
2. Exclude any pid that is the live QEMU process of a known `VmRecord`
   (`Host::all_records` + `Host::vm_pid`-equivalent match by pidfile/cmdline,
   same liveness check `vm_pid` already does for Native VMs — so a process
   this host itself is tracking is never double-listed).
3. For every remaining pid, best-effort-parse argv into a
   `DiscoveredVm { pid, name: Option<String>, cpus: Option<u32>,
   memory_mb: Option<u32>, disk_path: Option<PathBuf>, ssh_port:
   Option<u16>, raw_cmdline: String }`. Parsing failures leave fields
   `None` — never fabricated.

New capability `localvm.discover` (no args) returning the list above,
read-only, no job — same shape as `localvm.detect`.

### Adopt

New capability `localvm.adopt{pid, name}` (`name` user-supplied or
defaulted from the parsed argv, must be unique among existing records —
reuses the name-collision check `localvm.deploy` already has):

- Re-validates the pid is still alive and still a `qemu-system-*` process
  not already tracked (race: someone could Adopt a process that exited
  or got deployed-over between discovery and the click).
- Writes a `VmRecord` with `origin: Adopted`, the parsed
  `cpus`/`memory_mb`/`disk_gb` (disk size read from the file at
  `disk_path` via `qemu-img info` when present, else `0`/unknown),
  `vnc_display`/`vnc_password`/`image_url`/`image_sha256` left at sentinel
  "unknown" values, `ssh_port` from the parsed hostfwd rule or `None`.
- Not a durable job — synchronous, non-destructive (it only starts
  *tracking* an already-running process, nothing is launched or changed on
  the host).

`VmRecord` gets a new field: `#[serde(default)] pub origin: VmOrigin`
(`Native` default for backward compatibility with existing stored
records — every record written before this change has no `origin` field
and must deserialize as `Native`). `VmOrigin` is `{ Native, Adopted }`.

### Capability gating by origin

`localvm.start`, `localvm.console` (VNC), and anything that relies on
`image_url`/`vnc_password` reject with a clear `InvalidInput` error for
`origin: Adopted` records ("this VM wasn't deployed by RemotEase — start/
console aren't available for it"). `localvm.stop` and `localvm.destroy`
work on both origins unchanged — `Host::terminate`/`probe_state` only need
the pid, which both origins have.

## 4. Inventory cleanup (`vps` rows)

### `Inventory::delete_vps`

New method on `Inventory` (`crates/remotease-inventory/src/vps.rs`,
alongside `set_status`/`set_host_key`):

```
pub async fn delete_vps(&self, id: i64) -> Result<Vps>
```

Fetches the row (for its `key_ref`/`password_ref`, needed by the caller to
clean up secrets), then `DELETE FROM vps WHERE id = ?`, `NotFound` if
already gone. Returns the deleted row so the capability shell can resolve
and delete its secret refs afterward.

### `vps.cleanup{id}` capability

New capability, `crates/remotease-app-vps/src/import.rs` (alongside
`vps.probe`/`vps.import`):

1. Reject unless the row's current status is `Unreachable` or `Destroyed`
   — `InvalidInput` otherwise ("only unreachable or destroyed boxes can be
   cleaned up").
2. If `Unreachable`: re-run the same reachability check `vps.probe` does,
   synchronously, one more time. If it now succeeds, abort with an error
   telling the user the box came back and status was restored to
   `Reachable` (call `set_status(Reachable)` before returning) — cleanup
   never deletes a box that just answered.
3. On confirmed-still-unreachable or `Destroyed`: `delete_vps`, then
   `secrets.delete` for `key_ref` and `password_ref` if present (best
   effort — log, don't fail the cleanup, if a secret is already gone).

Not a durable job: no cloud resource is destroyed here (if the box was
`market.provision`ed, the actual deprovisioning already happened via
`market.destroy`, which is what produced the `Destroyed` status in the
first place — this capability only ever removes RemotEase's bookkeeping
row). A synchronous capability behind a UI confirm dialog is proportionate
to the actual risk.

### `localvm.cleanup{name}` capability

New capability, mirrors the above for local records:

1. Reject unless `probe_state(name)` is `"stopped"` (no live pid) —
   `InvalidInput` otherwise ("stop the VM before cleaning it up").
2. `Host::delete_record` (already exists) + remove the `vm_dir` (disk,
   pidfile, sockets) from disk — today's `localvm.destroy` job already does
   this disk removal; `cleanup` reuses the same helper, just without the
   job/approval wrapper, since a confirmed-stopped VM's teardown has no
   destructive side effect requiring human approval (unlike `destroy`,
   which can run against a VM that's still *running*).

## 5. UI changes

- `Vms.tsx`: new "Unmanaged" section fed by `localvm.discover`, each row
  showing parsed fields (or "unknown"), a one-click **Adopt** button. Once
  adopted, the row moves to the normal list, tagged "Adopted" (vs.
  "Deployed") so the user understands Start/Console are unavailable.
- `Vms.tsx`: existing rows (Native or Adopted) get a **Clean up** button,
  enabled only when `probe_state == "stopped"`. Confirm dialog states this
  deletes the record and its disk.
- `Inventory.tsx`: a **Clean up** button per row, enabled only for
  `Unreachable`/`Destroyed` status (greyed out otherwise with a tooltip
  explaining why). Confirm dialog states this is a one-way delete of the
  RemotEase-side record (and, for a cloud box, that the box itself was
  already deprovisioned if `Destroyed`, or that the box may still exist
  and keep running if `Unreachable` — RemotEase is only forgetting it).

## 6. Definitions of done

- `localvm.discover` lists a hand-launched `qemu-system-*` process (spawned
  directly in a test, not via `localvm.deploy`) and does **not** list a
  process that *is* a tracked `VmRecord`'s live QEMU.
- `localvm.adopt` on a discovered pid creates a `VmRecord{origin: Adopted}`
  that then appears in `localvm.list`; a second `adopt` call on the same
  pid after the first succeeded fails (already tracked).
- `localvm.start`/`localvm.console` on an `Adopted` record return a clear
  `InvalidInput` error; `localvm.stop` successfully terminates it via pid.
- A pre-existing `VmRecord` serialized without an `origin` field
  deserializes as `Native` (a test fixture with the old JSON shape proves
  this).
- `vps.cleanup` on an `Unreachable` row that re-probes successfully
  restores it to `Reachable` and does **not** delete it; on one that's
  still unreachable, deletes the row and its secret refs (test asserts
  `get_vps` now 404s and the secret refs are gone from the store).
- `vps.cleanup` on a `Reachable`/`Imported`/`Hardening`/`Hardened` row is
  rejected with `InvalidInput`.
- `localvm.cleanup` on a running VM is rejected; on a stopped one, deletes
  the record and its `vm_dir` from disk.
- UI: `Vms.tsx` shows a hand-launched QEMU process under "Unmanaged" with a
  working Adopt button; `Inventory.tsx`'s Clean up button is disabled
  (with a tooltip) on anything but `Unreachable`/`Destroyed` rows.

- [x] Approved by user

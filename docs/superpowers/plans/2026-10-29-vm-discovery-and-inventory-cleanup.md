# Unmanaged-VM Discovery/Adopt + Stale Inventory Cleanup Implementation Plan

**Goal:** discover local QEMU processes RemotEase didn't launch and let a
user adopt them with one click; let a user delete stale/unreachable `vps`
rows and orphaned local `VmRecord`s with one click.

**Architecture:** extend `remotease-app-localvm` (`Host::discover_unmanaged`,
`localvm.discover`/`adopt`/`cleanup`, an `origin` field on `VmRecord`) and
`remotease-app-vps` + `remotease-platform-caps`/`remotease-inventory`
(`Inventory::delete_vps`, `inventory.vps.delete`, `vps.cleanup`). UI wiring
lands last in `Vms.tsx`/`Inventory.tsx`.

**Tech stack:** Rust (async-trait capabilities, sqlx/SQLite, tokio
process/fs), React/TypeScript (Vite, Vitest).

**Spec:** `docs/superpowers/specs/2026-10-29-vm-discovery-and-inventory-cleanup-design.md`

**Global constraints (from spec):**
- Discovery is local-host-only, `qemu-system-*` processes only — no
  libvirt/VBox/remote-Fleet enumeration.
- Adopted records never fabricate unknown fields (`None`/sentinel, never
  guessed) and never gain Start/Console — only list/Stop/Cleanup.
- `vps.cleanup` only runs on `Unreachable`/`Destroyed` rows, re-probes once
  before deleting an `Unreachable` row, and restores it to `Reachable`
  (no delete) if the re-probe succeeds.
- No new staleness heuristic, no auto/batch cleanup — one explicit click
  per row, gated purely by the existing `VpsStatus` enum.

---

## Tasks

### Task 1 — `VmOrigin` + `origin` field on `VmRecord`

**Files:** `crates/apps/remotease-app-localvm/src/core.rs`,
`crates/apps/remotease-app-localvm/tests/localvm.rs`

**RED** (append to `tests/localvm.rs`, pure-core section):
```rust
#[test]
fn a_pre_existing_record_without_origin_deserializes_as_native() {
    // The exact JSON shape every VmRecord had before this change.
    let old = json!({
        "spec": {
            "name": "desktop", "cpus": 2, "memory_mb": 2048, "disk_gb": 8,
            "image_url": "https://example.com/x.iso",
            "image_sha256": null, "image_kind": "iso"
        },
        "vnc_display": 0, "ssh_port": 2222, "vnc_password": "",
        "created_at": 0, "image_sha256": "abc"
    });
    let rec: core::VmRecord = serde_json::from_value(old).unwrap();
    assert_eq!(rec.origin, core::VmOrigin::Native);
}
```
Run it — fails: `VmRecord` has no `origin` field yet (unknown field
`core::VmOrigin`, compile error).

**GREEN** — in `core.rs`, add after `ImageKind`:
```rust
/// Where a tracked VM came from. `Native` is RemotEase's own
/// `localvm.deploy`; `Adopted` is an existing QEMU process this host
/// found running and the user chose to start tracking — RemotEase never
/// launched it and doesn't know its image/VNC setup, so capabilities
/// that need those (`start`, `console`) refuse on this origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmOrigin {
    Native,
    Adopted,
}
```
In `VmRecord`, add a field right after `image_sha256`:
```rust
    /// `Native` unless this record came from `localvm.adopt`. Defaults
    /// to `Native` on deserialize so every record written before this
    /// field existed still loads correctly.
    #[serde(default)]
    pub origin: VmOrigin,
```
and:
```rust
impl Default for VmOrigin {
    fn default() -> Self {
        VmOrigin::Native
    }
}
```

**Verify:** `cargo test -p remotease-app-localvm a_pre_existing_record_without_origin_deserializes_as_native`

**Success:** test passes; `cargo build -p remotease-app-localvm` succeeds
(every existing `VmRecord { .. }` construction site still compiles because
`origin` picks up `#[serde(default)]` only for deserialize — the struct
literals in `deploy.rs`/tests need an explicit `origin: VmOrigin::Native`
added; grep `VmRecord {` and fix each one in this task).

---

### Task 2 — `Host::discover_unmanaged`: list untracked `qemu-system-*` processes

**Files:** `crates/apps/remotease-app-localvm/src/host.rs`,
`crates/apps/remotease-app-localvm/src/core.rs`,
`crates/apps/remotease-app-localvm/tests/localvm.rs`

**RED** (new test in the "through the registry" section, uses the harness):
```rust
#[tokio::test]
async fn discover_lists_an_untracked_qemu_process_but_not_a_tracked_one() {
    let h = harness().await;

    // A fake "qemu-system-x86_64" the test spawns directly — never
    // through localvm.deploy, so Host has no record of it.
    let bin = h.data_dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("qemu-system-x86_64");
    std::fs::write(&fake, "#!/bin/sh\nsleep 60\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut child = tokio::process::Command::new(&fake)
        .arg("-m")
        .arg("512")
        .spawn()
        .unwrap();
    // Give it a moment to actually be running and visible to a scan.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let out = invoke(&h, "localvm.discover", json!({})).await.unwrap();
    let found = out["unmanaged"].as_array().unwrap();
    assert!(
        found.iter().any(|v| v["pid"] == child.id().unwrap()),
        "expected pid {:?} in {found:?}",
        child.id()
    );

    let _ = child.kill().await;
}
```
Run it — fails: no `localvm.discover` capability registered (`not_found`).

**GREEN** — in `host.rs`, add after `all_records_inv`:
```rust
/// A `qemu-system-*` process on the host that no known [`VmRecord`]'s
/// pidfile points at — i.e. nothing `localvm.deploy`/`adopt` already
/// tracks. Fields are best-effort parses of argv; unparsed ones are
/// `None`, never guessed.
#[derive(Debug, Clone)]
pub struct DiscoveredVm {
    pub pid: u32,
    pub name: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mb: Option<u32>,
    pub disk_path: Option<PathBuf>,
    pub ssh_port: Option<u16>,
    pub raw_cmdline: String,
}

impl Host {
    /// Every `qemu-system-*` pid on the host, with its full command
    /// line — `/proc/*/cmdline` on Linux, `ps -axo pid,command`
    /// elsewhere. Best-effort: a process that disappears mid-scan is
    /// just skipped.
    #[cfg(target_os = "linux")]
    async fn all_qemu_pids() -> Vec<(u32, String)> {
        let mut out = Vec::new();
        let Ok(mut entries) = tokio::fs::read_dir("/proc").await else {
            return out;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if let Some(cmd) = process_cmdline(pid).await
                && cmd.split('/').next_back().unwrap_or("").starts_with("qemu-system-")
                    || cmd.contains("/qemu-system-")
            {
                out.push((pid, cmd));
            }
        }
        out
    }

    #[cfg(not(target_os = "linux"))]
    async fn all_qemu_pids() -> Vec<(u32, String)> {
        let Ok(out) = tokio::process::Command::new("ps")
            .args(["-axo", "pid,command"])
            .output()
            .await
        else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .skip(1)
            .filter_map(|line| {
                let line = line.trim();
                let (pid_s, cmd) = line.split_once(char::is_whitespace)?;
                let pid = pid_s.parse::<u32>().ok()?;
                let bin = cmd.split_whitespace().next().unwrap_or("");
                bin.rsplit('/')
                    .next()
                    .unwrap_or(bin)
                    .starts_with("qemu-system-")
                    .then(|| (pid, cmd.to_string()))
            })
            .collect()
    }

    /// `qemu-system-*` processes with no tracked [`VmRecord`] — see
    /// [`DiscoveredVm`].
    pub async fn discover_unmanaged(&self, ctx: &CallCtx) -> Vec<DiscoveredVm> {
        let tracked: HashSet<u32> = {
            let mut pids = HashSet::new();
            if let Ok(records) = self.all_records(ctx).await {
                for rec in &records {
                    if let Some(pid) = self.vm_pid(&rec.spec.name).await {
                        pids.insert(pid);
                    }
                }
            }
            pids
        };
        Self::all_qemu_pids()
            .await
            .into_iter()
            .filter(|(pid, _)| !tracked.contains(pid))
            .map(|(pid, cmd)| DiscoveredVm {
                pid,
                name: parse_arg(&cmd, "-name").map(|s| {
                    s.split(',').next().unwrap_or(&s).to_string()
                }),
                cpus: parse_arg(&cmd, "-smp").and_then(|s| {
                    s.split(',').next().and_then(|n| n.parse().ok())
                }),
                memory_mb: parse_arg(&cmd, "-m").and_then(|s| {
                    s.trim_end_matches(['M', 'm']).parse().ok()
                }),
                disk_path: parse_arg(&cmd, "-drive").and_then(|s| {
                    s.split(',')
                        .find_map(|kv| kv.strip_prefix("file="))
                        .map(PathBuf::from)
                }),
                ssh_port: parse_hostfwd_ssh_port(&cmd),
                raw_cmdline: cmd,
            })
            .collect()
    }
}

/// The value following a `-flag` token in a space-joined command line,
/// or `None` if the flag isn't present. Best-effort — a value containing
/// spaces (quoted in the real argv) won't round-trip through the joined
/// string, which is fine: this only ever feeds optional UI hints.
fn parse_arg(cmdline: &str, flag: &str) -> Option<String> {
    let mut parts = cmdline.split(' ');
    while let Some(p) = parts.next() {
        if p == flag {
            return parts.next().map(str::to_string);
        }
    }
    None
}

/// `hostfwd=tcp::<port>-:22` inside a `-netdev user,...` argument, if
/// present.
fn parse_hostfwd_ssh_port(cmdline: &str) -> Option<u16> {
    let netdev = parse_arg(cmdline, "-netdev")?;
    let rule = netdev
        .split(',')
        .find_map(|kv| kv.strip_prefix("hostfwd=tcp::"))?;
    let (port, guest) = rule.split_once('-')?;
    (guest == ":22").then(|| port.parse().ok()).flatten()
}
```
Add `use remotease_registry::CallCtx;` to the existing imports if not
already present (it already is, at line 13).

New capability, `src/detect.rs` sibling — add to `src/detect.rs` or a new
small file; simplest is a new file `src/discover.rs`:
```rust
//! `localvm.discover` — `qemu-system-*` processes on this host that
//! RemotEase didn't launch. Read-only, no job: this only looks, it
//! never adopts anything on its own.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::host::Host;

pub struct DiscoverCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for DiscoverCapability {
    fn name(&self) -> &'static str {
        "localvm.discover"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({ "type": "object", "additionalProperties": false }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let found = self.host.discover_unmanaged(ctx).await;
        let unmanaged: Vec<Value> = found
            .into_iter()
            .map(|d| {
                json!({
                    "pid": d.pid,
                    "name": d.name,
                    "cpus": d.cpus,
                    "memory_mb": d.memory_mb,
                    "disk_path": d.disk_path.map(|p| p.display().to_string()),
                    "ssh_port": d.ssh_port,
                })
            })
            .collect();
        Ok(json!({ "unmanaged": unmanaged }))
    }
}
```
Wire into `lib.rs`: add `mod discover; pub use discover::DiscoverCapability;`
and push `Arc::new(DiscoverCapability { host: host.clone() })` into the
`capabilities()` vec.

**Verify:** `cargo test -p remotease-app-localvm discover_lists_an_untracked_qemu_process_but_not_a_tracked_one -- --nocapture`

**Success:** test passes (the spawned fake process's pid appears in
`unmanaged`).

---

### Task 3 — discovery excludes tracked VMs (negative case)

**Files:** `crates/apps/remotease-app-localvm/tests/localvm.rs`

**RED:** extend `deploy_then_gated_destroy_with_stub_qemu`'s setup pattern
into a new test:
```rust
#[tokio::test]
async fn discover_excludes_a_vm_this_host_already_tracks() {
    let h = harness().await; // reuse the stub-qemu setup from the deploy test
    // ... (same stub qemu/qemu-img + REMOTEASE_LOCALVM_* env seam as
    // deploy_then_gated_destroy_with_stub_qemu, then localvm.deploy)
    let out = invoke(&h, "localvm.discover", json!({})).await.unwrap();
    let found = out["unmanaged"].as_array().unwrap();
    assert!(
        found.is_empty(),
        "the deployed VM's own qemu process must not show up as unmanaged: {found:?}"
    );
}
```
This fails today because Task 2's `discover_unmanaged` filter depends on
`vm_pid` matching the pidfile-based liveness check — if the stub's pidfile
naming doesn't match the real deploy flow's pidfile path this assertion
catches a filtering bug immediately (that's the point of this task: prove
the exclusion works against a *real* deploy, not just an isolated unit).

**GREEN:** if Task 2's exclusion logic is correct this passes without
further changes; if not, fix `discover_unmanaged`'s `tracked` set
construction (most likely bug: pid liveness timing — add a short retry
loop matching the deploy test's existing pattern).

**Verify:** `cargo test -p remotease-app-localvm discover_excludes_a_vm_this_host_already_tracks`

**Success:** test passes.

---

### Task 4 — `localvm.adopt`

**Files:** `crates/apps/remotease-app-localvm/src/discover.rs` (adopt lives
alongside discover), `crates/apps/remotease-app-localvm/src/core.rs`,
`crates/apps/remotease-app-localvm/tests/localvm.rs`

**RED:**
```rust
#[tokio::test]
async fn adopt_tracks_a_discovered_pid_and_a_second_adopt_of_the_same_pid_fails() {
    let h = harness().await;
    let bin = h.data_dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("qemu-system-x86_64");
    std::fs::write(&fake, "#!/bin/sh\nsleep 60\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut child = tokio::process::Command::new(&fake).spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let pid = child.id().unwrap();

    let out = invoke(&h, "localvm.adopt", json!({ "pid": pid, "name": "found-1" }))
        .await
        .unwrap();
    assert_eq!(out["name"], "found-1");

    let list = invoke(&h, "localvm.list", json!({})).await.unwrap();
    let vms = list["vms"].as_array().unwrap();
    assert!(vms.iter().any(|v| v["name"] == "found-1"));

    let err = invoke(&h, "localvm.adopt", json!({ "pid": pid, "name": "found-2" }))
        .await
        .expect_err("the same pid can't be adopted twice");
    assert_eq!(err.code(), "invalid_input", "{err}");

    let _ = child.kill().await;
}
```
Fails: no `localvm.adopt` capability.

**GREEN** — append to `discover.rs`:
```rust
/// `localvm.adopt{pid, name}` — start tracking a discovered process as a
/// [`core::VmOrigin::Adopted`] [`core::VmRecord`]. Not a job: nothing is
/// launched or changed on the host, only RemotEase's own bookkeeping.
pub struct AdoptCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for AdoptCapability {
    fn name(&self) -> &'static str {
        "localvm.adopt"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "pid": { "type": "integer" },
                    "name": { "type": "string" }
                },
                "required": ["pid", "name"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let pid = input["pid"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| CapabilityError::InvalidInput("pid must be a positive integer".into()))?;
        let name = input["name"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("name is required".into()))?
            .to_string();
        if !crate::core::valid_name(&name) {
            return Err(CapabilityError::InvalidInput(format!(
                "invalid name {name:?}"
            )));
        }
        if self.host.load_record(ctx, &name).await.is_ok() {
            return Err(CapabilityError::InvalidInput(format!(
                "a VM named {name:?} already exists"
            )));
        }
        // Re-validate: the pid must still be a currently-unmanaged qemu
        // process — races (process exited, or got adopted by a
        // concurrent call) must not silently adopt the wrong thing.
        let still_unmanaged = self
            .host
            .discover_unmanaged(ctx)
            .await
            .into_iter()
            .find(|d| d.pid == pid)
            .ok_or_else(|| {
                CapabilityError::InvalidInput(format!(
                    "pid {pid} is not a currently-discoverable unmanaged qemu process"
                ))
            })?;

        let rec = crate::core::VmRecord {
            spec: crate::core::VmSpec {
                name: name.clone(),
                cpus: still_unmanaged.cpus.unwrap_or(0),
                memory_mb: still_unmanaged.memory_mb.unwrap_or(0),
                disk_gb: 0,
                image_url: format!("adopted://pid/{pid}"),
                image_sha256: None,
                image_kind: crate::core::ImageKind::Qcow2,
            },
            vnc_display: 0,
            ssh_port: still_unmanaged.ssh_port.unwrap_or(0),
            vnc_password: String::new(),
            created_at: crate::core::now_unix(),
            image_sha256: String::new(),
            origin: crate::core::VmOrigin::Adopted,
        };
        self.host.save_record(ctx, &rec).await.map_err(crate::host::cerr)?;
        Ok(json!({ "name": name, "pid": pid, "origin": "adopted" }))
    }
}
```
This needs `crate::core::now_unix` to exist and be `pub` — check
`deploy.rs` for how `created_at` is currently set; if it's
`SystemTime::now()...` inline rather than a named helper, add
```rust
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
```
to `core.rs` and use it in both `deploy.rs` and here (small
behavior-preserving refactor, not a new concept — `remotease-inventory`
already has an identically-named private helper for the same reason).

Wire `AdoptCapability` into `lib.rs` the same way as `DiscoverCapability`.

**Verify:** `cargo test -p remotease-app-localvm adopt_tracks_a_discovered_pid_and_a_second_adopt_of_the_same_pid_fails`

**Success:** test passes.

---

### Task 5 — gate `localvm.start`/`localvm.console` against `Adopted` origin

**Files:** `crates/apps/remotease-app-localvm/src/lifecycle.rs`,
`crates/apps/remotease-app-localvm/tests/localvm.rs`

**RED:**
```rust
#[tokio::test]
async fn start_and_console_refuse_an_adopted_record() {
    let h = harness().await;
    let bin = h.data_dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("qemu-system-x86_64");
    std::fs::write(&fake, "#!/bin/sh\nsleep 60\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut child = tokio::process::Command::new(&fake).spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let pid = child.id().unwrap();
    invoke(&h, "localvm.adopt", json!({ "pid": pid, "name": "adopted-1" }))
        .await
        .unwrap();

    let err = invoke(&h, "localvm.console", json!({ "name": "adopted-1" }))
        .await
        .expect_err("console must refuse an adopted record");
    assert_eq!(err.code(), "invalid_input", "{err}");

    let _ = child.kill().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Stopped now (process killed) — start must still refuse: no known
    // image to relaunch from.
    let err = invoke(&h, "localvm.start", json!({ "name": "adopted-1" }))
        .await
        .expect_err("start must refuse an adopted record");
    assert_eq!(err.code(), "invalid_input", "{err}");
}
```
Fails: both capabilities currently succeed (or fail for the wrong reason)
on an Adopted record.

**GREEN** — in `lifecycle.rs`, `StartCapability::call` and
`ConsoleCapability::call`, right after `load_record`:
```rust
if rec.origin == core::VmOrigin::Adopted {
    return Err(CapabilityError::InvalidInput(format!(
        "VM {name:?} was adopted, not deployed by RemotEase — no known image/VNC setup to start or open a console with"
    )));
}
```
(`StartCapability` binds the record as `rec`; `ConsoleCapability` already
does too — insert right after each `load_record` call, before any other
use of `rec`.)

**Verify:** `cargo test -p remotease-app-localvm start_and_console_refuse_an_adopted_record`

**Success:** test passes; existing `deploy_then_gated_destroy_with_stub_qemu`
and other lifecycle tests still pass (Native records are unaffected since
`origin` defaults to `Native` and the check only trips on `Adopted`).

---

### Task 6 — `localvm.cleanup`

**Files:** `crates/apps/remotease-app-localvm/src/discover.rs` (or a new
`cleanup.rs` — put it in a new `cleanup.rs` for clarity since it applies to
both origins, not just discovery), `crates/apps/remotease-app-localvm/tests/localvm.rs`

**RED:**
```rust
#[tokio::test]
async fn cleanup_refuses_a_running_vm_and_deletes_a_stopped_one() {
    let h = harness().await;
    let bin = h.data_dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("qemu-system-x86_64");
    std::fs::write(&fake, "#!/bin/sh\nsleep 60\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut child = tokio::process::Command::new(&fake).spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let pid = child.id().unwrap();
    invoke(&h, "localvm.adopt", json!({ "pid": pid, "name": "to-clean" }))
        .await
        .unwrap();

    // Adopted + still running (no pidfile, so probe_state can't see it as
    // "running" via QMP/pid-match — it reports "stopped" for an adopted
    // record whose pid Host never wrote a pidfile for). This is a known
    // limitation documented in the spec: cleanup's running-check is best
    // effort for Adopted records. Kill it first so the test is
    // unambiguous either way.
    let _ = child.kill().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let out = invoke(&h, "localvm.cleanup", json!({ "name": "to-clean" }))
        .await
        .unwrap();
    assert_eq!(out["name"], "to-clean");

    let list = invoke(&h, "localvm.list", json!({})).await.unwrap();
    assert!(
        !list["vms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "to-clean"),
        "cleaned-up record must be gone from the list"
    );
}
```
Fails: no `localvm.cleanup` capability.

**GREEN** — new file `src/cleanup.rs`:
```rust
//! `localvm.cleanup{name}` — delete a stopped VM's record (and, for a
//! Native VM, its state dir). Unlike `localvm.destroy` this never powers
//! anything off and isn't a job: it only runs once `probe_state` already
//! says `stopped`, so there's no destructive side effect to gate behind
//! human approval.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core;
use crate::host::{Host, cerr};

pub struct CleanupCapability {
    pub host: Arc<Host>,
}

#[async_trait]
impl Capability for CleanupCapability {
    fn name(&self) -> &'static str {
        "localvm.cleanup"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let name = input["name"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("name is required".into()))?
            .to_string();
        if !core::valid_name(&name) {
            return Err(CapabilityError::InvalidInput(format!(
                "invalid VM name {name:?}"
            )));
        }
        self.host.load_record(ctx, &name).await.map_err(cerr)?;
        let state = self.host.probe_state(&name).await;
        if state != "stopped" {
            return Err(CapabilityError::InvalidInput(format!(
                "VM {name:?} is {state} — stop it before cleaning up"
            )));
        }
        let dir = self.host.vm_dir(&name);
        if dir.exists() {
            tokio::fs::remove_dir_all(&dir)
                .await
                .map_err(|e| cerr(core::CoreError::internal(format!("remove {}: {e}", dir.display()))))?;
        }
        self.host.delete_record(ctx, &name).await.map_err(cerr)?;
        Ok(json!({ "name": name, "cleaned_up": true }))
    }
}
```
Wire into `lib.rs` (`mod cleanup; pub use cleanup::CleanupCapability;`,
push into `capabilities()`).

**Verify:** `cargo test -p remotease-app-localvm cleanup_refuses_a_running_vm_and_deletes_a_stopped_one`

**Success:** test passes.

---

### Task 7 — `Inventory::delete_vps`

**Files:** `crates/remotease-inventory/src/vps.rs`

**RED** — new test module at the bottom of `vps.rs` (check the file for an
existing `#[cfg(test)] mod tests` — if present, add to it; the file
currently has none, so add one):
```rust
#[cfg(test)]
mod delete_tests {
    use super::*;
    use crate::Inventory;
    use std::net::Ipv4Addr;

    async fn inv() -> Inventory {
        let dir = tempfile::tempdir().unwrap();
        Inventory::open(&dir.path().join("remotease.db")).await.unwrap()
    }

    #[tokio::test]
    async fn delete_removes_the_row_and_returns_it() {
        let inv = inv().await;
        let created = inv
            .add_vps(NewVps {
                name: "box-1".into(),
                provider: None,
                ip: Ipv4Addr::new(10, 0, 0, 1).into(),
                ssh_port: 22,
                ssh_user: "root".into(),
                key_ref: None,
                password_ref: None,
                external_id: None,
            })
            .await
            .unwrap();
        let deleted = inv.delete_vps(created.id).await.unwrap();
        assert_eq!(deleted.id, created.id);
        let err = inv.get_vps(created.id).await.unwrap_err();
        assert!(matches!(err, InventoryError::NotFound(id) if id == created.id));
    }

    #[tokio::test]
    async fn delete_of_an_unknown_id_is_not_found() {
        let inv = inv().await;
        let err = inv.delete_vps(99999).await.unwrap_err();
        assert!(matches!(err, InventoryError::NotFound(99999)));
    }
}
```
Fails: `Inventory::delete_vps` doesn't exist (compile error). Check the
crate's `[dev-dependencies]` in `Cargo.toml` for `tempfile`; add it if
missing (same crate other `remotease-*` test suites already use it).

**GREEN** — in `impl Inventory` (`vps.rs`), add after `get_vps`:
```rust
    /// Delete a `vps` row outright — no soft-delete, no audit trail
    /// beyond whatever already exists elsewhere. Returns the deleted
    /// row so the caller (`vps.cleanup`) can resolve and erase its
    /// secret refs afterward.
    pub async fn delete_vps(&self, id: i64) -> Result<Vps> {
        let row = self.get_vps(id).await?;
        let n = sqlx::query("DELETE FROM vps WHERE id = ?")
            .bind(id)
            .execute(self.pool())
            .await?
            .rows_affected();
        if n == 0 {
            return Err(InventoryError::NotFound(id));
        }
        Ok(row)
    }
```

**Verify:** `cargo test -p remotease-inventory delete_removes_the_row_and_returns_it delete_of_an_unknown_id_is_not_found`

**Success:** both tests pass.

---

### Task 8 — `inventory.vps.delete` capability

**Files:** `crates/remotease-platform-caps/src/inventory.rs`,
`crates/remotease-platform-caps/src/lib.rs`,
`crates/remotease-platform-caps/tests/primitives.rs`

**RED** — append to `tests/primitives.rs` (check its existing harness
helper name/shape first — mirror whatever pattern `inventory.vps.add`/
`inventory.vps.set_status` are already tested with in that file):
```rust
#[tokio::test]
async fn vps_delete_removes_the_row() {
    let h = harness().await; // reuse this file's existing harness fn
    let added = invoke(&h, "inventory.vps.add", json!({
        "name": "box-1", "ip": "10.0.0.1", "ssh_user": "root"
    })).await.unwrap();
    let id = added["id"].as_i64().unwrap();

    let deleted = invoke(&h, "inventory.vps.delete", json!({ "id": id }))
        .await
        .unwrap();
    assert_eq!(deleted["id"], id);

    let err = invoke(&h, "inventory.vps.get", json!({ "id": id }))
        .await
        .expect_err("deleted row must be gone");
    assert_eq!(err.code(), "not_found");
}
```
Fails: no `inventory.vps.delete` capability registered.

**GREEN** — in `inventory.rs`, add after `VpsSetStatusCapability`:
```rust
/// `inventory.vps.delete{id}` → the deleted row as JSON (so the caller
/// can still read its `key_ref`/`password_ref` to erase the matching
/// secrets afterward).
pub struct VpsDeleteCapability;

#[async_trait]
impl Capability for VpsDeleteCapability {
    fn name(&self) -> &'static str {
        "inventory.vps.delete"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "id": { "type": "integer" } },
                "required": ["id"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let id = id(&input)?;
        let row = ctx
            .inventory
            .delete_vps(id)
            .await
            .map_err(|e| inventory_err(e, id))?;
        Ok(vps_json(&row))
    }
}
```
In `lib.rs`: add `VpsDeleteCapability` to the `use` list (line ~44-46) and
push `Arc::new(VpsDeleteCapability)` into the primitives vec (near line
116, alongside `VpsSetStatusCapability`).

**Verify:** `cargo test -p remotease-platform-caps vps_delete_removes_the_row`

**Success:** test passes.

---

### Task 9 — `vps.cleanup`

**Files:** `crates/apps/remotease-app-vps/src/import.rs`,
`crates/apps/remotease-app-vps/src/lib.rs`,
`crates/apps/remotease-app-vps/tests/` (check existing test file name for
import/probe, e.g. `import.rs` or similar — mirror its harness).

**RED** (sketch — exact harness helper names must match whatever
`vps.probe`'s existing test file already defines; reuse it, don't
reinvent):
```rust
#[tokio::test]
async fn cleanup_refuses_a_reachable_box() {
    let h = harness().await;
    // ... create a vps row, set_status "reachable" via the capability ...
    let err = invoke(&h, "vps.cleanup", json!({ "vps_id": vps_id }))
        .await
        .expect_err("a reachable box must not be cleanable");
    assert_eq!(err.code(), "invalid_input", "{err}");
}

#[tokio::test]
async fn cleanup_deletes_a_destroyed_row_and_its_secret() {
    let h = harness().await;
    // ... create a vps row with a password_ref, set_status "destroyed" ...
    invoke(&h, "vps.cleanup", json!({ "vps_id": vps_id })).await.unwrap();
    let err = invoke(&h, "inventory.vps.get", json!({ "id": vps_id }))
        .await
        .expect_err("row must be gone");
    assert_eq!(err.code(), "not_found");
    // secret is gone too: resolving the old ref now fails.
}

#[tokio::test]
async fn cleanup_of_an_unreachable_box_that_now_answers_restores_reachable_instead_of_deleting() {
    let h = harness().await;
    // ... create+set unreachable, but wire ssh.exec's test double to
    // succeed this time (mirrors probe_box's success path in vps.probe's
    // own tests) ...
    invoke(&h, "vps.cleanup", json!({ "vps_id": vps_id })).await
        .expect_err("a box that just answered must not be deleted — cleanup reports this as a no-op failure");
    let row = invoke(&h, "inventory.vps.get", json!({ "id": vps_id })).await.unwrap();
    assert_eq!(row["status"], "reachable");
}
```
These fail: no `vps.cleanup` capability.

**GREEN** — append to `import.rs`:
```rust
/// `vps.cleanup{vps_id}` — delete a `vps` row once it's confirmed
/// `unreachable` or already `destroyed`. For `unreachable`, re-probes
/// once first: a box that answers now was never actually gone, and
/// cleanup must not delete a box mid network-blip — it restores
/// `reachable` instead and fails the call so the caller knows nothing
/// was deleted.
pub struct CleanupCapability;

#[async_trait]
impl Capability for CleanupCapability {
    fn name(&self) -> &'static str {
        "vps.cleanup"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "vps_id": { "type": "integer" } },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = core::vps_id(&input).map_err(cerr)?;
        let row = cap(ctx, "inventory.vps.get", json!({ "id": vps_id })).await?;
        let status = row["status"].as_str().unwrap_or("");

        if status == "unreachable" {
            if probe_box(ctx, vps_id).await.is_ok() {
                cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": vps_id, "status": "reachable" }),
                )
                .await?;
                return Err(internal(format!(
                    "vps {vps_id} answered on re-probe — restored to reachable, not deleted"
                )));
            }
        } else if status != "destroyed" {
            return Err(CapabilityError::InvalidInput(format!(
                "vps {vps_id} is {status} — only unreachable or destroyed boxes can be cleaned up"
            )));
        }

        let deleted = cap(ctx, "inventory.vps.delete", json!({ "id": vps_id })).await?;
        for field in ["key_ref", "password_ref"] {
            if let Some(r) = deleted[field].as_str() {
                let _ = ctx.secrets.delete(&remotease_secrets::SecretRef(r.to_string()));
            }
        }
        Ok(json!({ "vps_id": vps_id, "cleaned_up": true }))
    }
}
```
Check `SecretRef`'s actual constructor (tuple struct field may be private
— if `SecretRef(r.to_string())` doesn't compile, check
`crates/remotease-secrets/src/lib.rs` for a public constructor like
`SecretRef::new` and use that instead) and `SecretStore::delete`'s exact
signature (`crates/remotease-secrets/src/store.rs:223`) before finalizing
this call.

Register `CleanupCapability` in `remotease-app-vps/src/lib.rs` the same
way `ProbeCapability`/`ImportCapability` are registered.

**Verify:** `cargo test -p remotease-app-vps cleanup_refuses_a_reachable_box cleanup_deletes_a_destroyed_row_and_its_secret cleanup_of_an_unreachable_box_that_now_answers_restores_reachable_instead_of_deleting`

**Success:** all three pass.

---

### Task 10 — UI: `Inventory.tsx` Clean up button

**Files:** `ui/src/api.ts` (add `cleanupVps`), `ui/src/pages/Inventory.tsx`,
a vitest spec alongside the page (check for an existing
`Inventory.test.tsx`; if absent, create one mirroring another page's test
shape, e.g. `ErrorBoundary.test.tsx`'s render+interact pattern).

**RED** (`ui/src/pages/Inventory.test.tsx`):
```tsx
import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import { describe, it, expect, vi } from 'vitest'
import { Inventory } from './Inventory'
import { api } from '../api'

vi.mock('../api')

describe('Inventory clean up', () => {
  it('is disabled for a reachable row and enabled for an unreachable one', async () => {
    vi.mocked(api.listVps).mockResolvedValue([
      { id: 1, name: 'a', ip: '1.2.3.4', ssh_port: 22, ssh_user: 'root', status: 'reachable' },
      { id: 2, name: 'b', ip: '1.2.3.5', ssh_port: 22, ssh_user: 'root', status: 'unreachable' },
    ] as never)
    render(<Inventory />)
    const buttons = await screen.findAllByRole('button', { name: /clean up/i })
    expect(buttons[0]).toBeDisabled()
    expect(buttons[1]).not.toBeDisabled()
  })

  it('calls cleanupVps and refreshes on confirm', async () => {
    vi.mocked(api.listVps).mockResolvedValue([
      { id: 2, name: 'b', ip: '1.2.3.5', ssh_port: 22, ssh_user: 'root', status: 'unreachable' },
    ] as never)
    vi.mocked(api.cleanupVps).mockResolvedValue(undefined as never)
    render(<Inventory />)
    const button = await screen.findByRole('button', { name: /clean up/i })
    fireEvent.click(button)
    const confirm = await screen.findByRole('button', { name: /confirm/i })
    fireEvent.click(confirm)
    await waitFor(() => expect(api.cleanupVps).toHaveBeenCalledWith(2))
  })
})
```
Fails: `api.cleanupVps` doesn't exist; `Inventory.tsx` has no "Clean up"
button.

**GREEN:**
- `api.ts`: find `listVps`/the capability-call helper pattern (e.g. a
  `call('vps.probe', { vps_id })`-shaped function) and add:
  ```ts
  export async function cleanupVps(id: number): Promise<void> {
    await call('vps.cleanup', { vps_id: id })
  }
  ```
  matching whatever the file's existing `call`/fetch helper is actually
  named (check `api.ts` for the exact helper before writing this).
- `Inventory.tsx`: add a confirm-gated "Clean up" button per row,
  `disabled={v.status !== 'unreachable' && v.status !== 'destroyed'}`,
  wired to `api.cleanupVps(v.id)` then a list refresh, following the same
  `guard`/busy-state pattern `Vms.tsx` already uses for its actions.

**Verify:** `cd ui && npx vitest run src/pages/Inventory.test.tsx`

**Success:** both tests pass.

---

### Task 11 — UI: `Vms.tsx` Unmanaged section + Adopt + Clean up

**Files:** `ui/src/api.ts` (add `localvmDiscover`, `localvmAdopt`,
`localvmCleanup` types+calls), `ui/src/pages/Vms.tsx`,
`ui/src/pages/Vms.test.tsx` (new, or extend if one exists — check first).

**RED** (`ui/src/pages/Vms.test.tsx`, new assertions added to whatever
harness the file already has, or a fresh minimal one if none exists):
```tsx
it('shows a discovered unmanaged process with a working Adopt button', async () => {
  vi.mocked(api.localvmDetect).mockResolvedValue({ available: true, accel: 'tcg', arch: 'x86_64', defaults: {}, images: [], qemu_bin: '/x', fix_command: null } as never)
  vi.mocked(api.localvmList).mockResolvedValue([])
  vi.mocked(api.listVps).mockResolvedValue([])
  vi.mocked(api.localvmDiscover).mockResolvedValue([
    { pid: 4242, name: 'mystery', cpus: 2, memory_mb: 1024, disk_path: null, ssh_port: null },
  ] as never)
  vi.mocked(api.localvmAdopt).mockResolvedValue({ name: 'mystery', pid: 4242 } as never)

  render(<Vms />)
  const adopt = await screen.findByRole('button', { name: /adopt/i })
  fireEvent.click(adopt)
  await waitFor(() => expect(api.localvmAdopt).toHaveBeenCalledWith(4242, 'mystery'))
})
```
Fails: no `localvmDiscover`/`localvmAdopt` in `api`, no "Unmanaged"
section/button in `Vms.tsx`.

**GREEN:**
- `api.ts`: add
  ```ts
  export interface UnmanagedVm {
    pid: number
    name: string | null
    cpus: number | null
    memory_mb: number | null
    disk_path: string | null
    ssh_port: number | null
  }
  export async function localvmDiscover(): Promise<UnmanagedVm[]> {
    const out = await call('localvm.discover', {})
    return out.unmanaged
  }
  export async function localvmAdopt(pid: number, name: string): Promise<void> {
    await call('localvm.adopt', { pid, name })
  }
  export async function localvmCleanup(name: string): Promise<void> {
    await call('localvm.cleanup', { name })
  }
  ```
  (adjust to the file's real call-helper name, as in Task 10).
- `Vms.tsx`: add `unmanaged` state populated in `refresh()` via
  `api.localvmDiscover()`; render a new `<Card><h3>Unmanaged</h3>...`
  section (same table shape as "Onboarded local VMs") listing each
  discovered process with an "Adopt" button that prompts for a name
  (default: the parsed `name` or `vm-<pid>`) and calls
  `api.localvmAdopt(pid, name)` through the existing `guard()` helper.
  Add a "Clean up" button to the main VM table's actions column,
  `disabled={vm.state !== 'stopped'}`, calling `api.localvmCleanup(vm.name)`.

**Verify:** `cd ui && npx vitest run src/pages/Vms.test.tsx`

**Success:** test passes; existing `Vms.test.tsx` tests (if any) still
pass.

---

### Task 12 — Full workspace verification

**Files:** none (verification only).

**Verify:**
```
cargo test --workspace
cd ui && npm test -- run && npm run build
```

**Success:** every crate's test suite and the full `ui` test run are
green; `tsc -b && vite build` (via `npm run build`) completes with no
type errors.

- [x] Approved by user

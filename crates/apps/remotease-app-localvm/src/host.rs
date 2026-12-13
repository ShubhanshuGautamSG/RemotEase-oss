//! Host glue for the `localvm` app: paths under the platform data dir,
//! hypervisor detection, image fetch/verify, the QEMU launch, QMP
//! control, pidfile liveness, and the `app_kv` record store. Every side
//! effect the app performs lives here; `core.rs` stays pure and the
//! capability shells orchestrate.

use std::collections::HashSet;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use remotease_inventory::Inventory;
use remotease_registry::CallCtx;
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream;

use crate::core::{
    self, ACCEL_ENV, CoreError, Hypervisor, KV_PREFIX, KV_SCOPE, MAX_IMAGE_BYTES, QEMU_BIN_ENV,
    QEMU_IMG_BIN_ENV, VmRecord, VmSpec,
};

/// Everything the app needs from the host, rooted at the platform data
/// dir (`<data_dir>/localvm/`).
#[derive(Debug)]
pub struct Host {
    root: PathBuf,
}

impl Host {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            root: data_dir.join("localvm"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/vms/<name>/` — the VM's state dir (disk, pidfile, QMP
    /// socket, serial log).
    pub fn vm_dir(&self, name: &str) -> PathBuf {
        self.root.join("vms").join(name)
    }

    /// `<root>/images/<key>` — the shared image cache. `key` is the
    /// pinned sha256 when known, else a hash of the URL.
    pub fn image_path(&self, key: &str) -> PathBuf {
        self.root.join("images").join(key)
    }

    /// The cache key for a spec's image: the pinned sha256 when set, else
    /// a hash of the URL. Deploy (`fetch_image`) and start both resolve
    /// the cached file through this, so an unpinned custom image — whose
    /// recorded content digest differs from its URL-hash key — is found
    /// again after a stop.
    pub fn image_key(spec: &VmSpec) -> String {
        core::image_key(spec)
    }

    /// The `qemu-system-<arch>` + `qemu-img` binaries and the accel the
    /// host can drive. Env overrides (`REMOTEASE_LOCALVM_QEMU_BIN` etc.)
    /// win over `PATH` lookup — the test seam.
    pub fn detect(&self) -> DetectResult {
        let arch = std::env::consts::ARCH;
        let system = format!("qemu-system-{}", qemu_arch(arch));
        let qemu_bin = env_or_path(QEMU_BIN_ENV, &system);
        let qemu_img_bin = env_or_path(QEMU_IMG_BIN_ENV, "qemu-img");
        let accel = match std::env::var(ACCEL_ENV) {
            Ok(v) if !v.is_empty() => v,
            _ => {
                if kvm_usable() {
                    "kvm".to_string()
                } else {
                    "tcg".to_string()
                }
            }
        };
        let fix_command = if qemu_bin.is_none() || qemu_img_bin.is_none() {
            core::qemu_fix_command(std::env::consts::OS, |pm| which(pm).is_some())
        } else {
            None
        };
        DetectResult {
            qemu_bin,
            qemu_img_bin,
            accel,
            arch: arch.to_string(),
            fix_command,
        }
    }

    /// Detection that must produce a runnable hypervisor — deploy fails
    /// with actionable messages rather than a partial result.
    pub fn hypervisor(&self) -> Result<Hypervisor, CoreError> {
        let d = self.detect();
        let missing = [
            d.qemu_bin
                .is_none()
                .then_some("qemu-system (e.g. `apt install qemu-system-x86`)"),
            d.qemu_img_bin
                .is_none()
                .then_some("qemu-img (e.g. `apt install qemu-utils`)"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(CoreError::invalid(format!(
                "no hypervisor available — missing {}",
                missing.join(" and ")
            )));
        }
        Ok(Hypervisor {
            qemu_bin: d.qemu_bin.unwrap(),
            qemu_img_bin: d.qemu_img_bin.unwrap(),
            accel: d.accel,
        })
    }

    // ----- records (app_kv under scope "localvm") -----

    fn kv(ctx: &CallCtx) -> remotease_inventory::AppKv {
        ctx.inventory.kv(KV_SCOPE)
    }

    pub async fn load_record(&self, ctx: &CallCtx, name: &str) -> Result<VmRecord, CoreError> {
        Self::kv(ctx)
            .get::<VmRecord>(&format!("{KV_PREFIX}{name}"))
            .await
            .map_err(|e| CoreError::internal(e.to_string()))?
            .ok_or_else(|| CoreError::notfound(format!("no VM named {name:?}")))
    }

    /// The record or `None` — for `list`, which must not fail on one VM.
    pub async fn find_record(inv: &Inventory, name: &str) -> Result<Option<VmRecord>, CoreError> {
        inv.kv(KV_SCOPE)
            .get::<VmRecord>(&format!("{KV_PREFIX}{name}"))
            .await
            .map_err(|e| CoreError::internal(e.to_string()))
    }

    pub async fn save_record(&self, ctx: &CallCtx, rec: &VmRecord) -> Result<(), CoreError> {
        Self::kv(ctx)
            .set(&rec.kv_key(), rec)
            .await
            .map_err(|e| CoreError::internal(e.to_string()))
    }

    pub async fn delete_record(&self, ctx: &CallCtx, name: &str) -> Result<(), CoreError> {
        Self::kv(ctx)
            .delete(&format!("{KV_PREFIX}{name}"))
            .await
            .map_err(|e| CoreError::internal(e.to_string()))
    }

    pub async fn all_records(&self, ctx: &CallCtx) -> Result<Vec<VmRecord>, CoreError> {
        let kv = Self::kv(ctx);
        let keys = kv
            .list()
            .await
            .map_err(|e| CoreError::internal(e.to_string()))?;
        let mut out = Vec::new();
        for key in keys.into_iter().filter(|k| k.starts_with(KV_PREFIX)) {
            match kv.get::<VmRecord>(&key).await {
                Ok(Some(rec)) => out.push(rec),
                // A corrupt row shouldn't blank the whole list — report
                // and keep going.
                Ok(None) | Err(_) => {
                    tracing::warn!("localvm: skipping unreadable record {key}");
                }
            }
        }
        out.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        Ok(out)
    }

    /// Inventory-free variant for the web layer's VNC proxy, which holds
    /// `Inventory` but not a `CallCtx`.
    pub async fn all_records_inv(inv: &Inventory) -> Result<Vec<VmRecord>, CoreError> {
        let kv = inv.kv(KV_SCOPE);
        let keys = kv
            .list()
            .await
            .map_err(|e| CoreError::internal(e.to_string()))?;
        let mut out = Vec::new();
        for key in keys.into_iter().filter(|k| k.starts_with(KV_PREFIX)) {
            if let Ok(Some(rec)) = kv.get::<VmRecord>(&key).await {
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// Local QEMU and VMware Fusion VM processes with no tracked
    /// [`VmRecord`] — see [`DiscoveredVm`].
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
        all_vm_processes()
            .await
            .into_iter()
            .filter(|(pid, _)| !tracked.contains(pid))
            .filter_map(|(pid, cmd)| discovered_vm(pid, cmd))
            .collect()
    }

    // ----- lifecycle -----

    /// The pid recorded in the VM's pidfile (QEMU writes it on
    /// `-daemonize`). `None` when the file is absent, unreadable or not a
    /// pid we could safely signal (0 and 1 are the process group and init;
    /// anything above `i32::MAX` would wrap to a negative pid, which
    /// `kill(2)` treats as a whole process group, or `-1` as "everything").
    pub async fn read_pid(&self, name: &str) -> Option<u32> {
        tokio::fs::read_to_string(self.vm_dir(name).join("qemu.pid"))
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|pid| (2..=i32::MAX as u32).contains(pid))
    }

    /// The pid of this VM's *live QEMU process*: the pidfile's pid, only if
    /// it is alive and its command line names this VM's directory. A stale
    /// pidfile (host reboot, crash) can point at an unrelated process that
    /// reused the number; we must never signal that.
    async fn vm_pid(&self, name: &str) -> Option<u32> {
        let pid = self.read_pid(name).await?;
        if !pid_alive(pid) {
            return None;
        }
        let dir = self.vm_dir(name);
        match process_cmdline(pid).await {
            Some(cmd) => cmd.contains(dir.to_string_lossy().as_ref()).then_some(pid),
            // Can't inspect it (non-unix, or it just exited): don't touch it.
            None => None,
        }
    }

    /// Last-resort stop for a VM whose QMP socket doesn't answer: SIGTERM
    /// its pidfile process, then SIGKILL if it's still alive after a few
    /// seconds. Returns whether the VM ended up stopped.
    pub async fn terminate(&self, name: &str) -> bool {
        let Some(pid) = self.vm_pid(name).await else {
            return self.probe_state(name).await == "stopped";
        };
        for (sig, tries) in [(15, 20), (9, 20)] {
            if !pid_alive(pid) {
                break;
            }
            signal_pid(pid, sig);
            for _ in 0..tries {
                if !pid_alive(pid) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        !pid_alive(pid)
    }

    /// Live state word for a VM: `"running"`/`"paused"`/… from QMP when
    /// the socket answers, else `"stopped"` when the pid is dead, else
    /// `"unknown"`.
    pub async fn probe_state(&self, name: &str) -> String {
        match self.qmp(name, "query-status").await {
            Ok(status) => status,
            Err(_) => match self.vm_pid(name).await {
                Some(_) => "unknown".to_string(),
                None => "stopped".to_string(),
            },
        }
    }

    /// One QMP command round-trip: connect to the VM's unix socket,
    /// consume the greeting, negotiate, execute, return the `status`
    /// string (for `query-status`) or the raw return value.
    #[cfg(unix)]
    pub async fn qmp(&self, name: &str, command: &str) -> Result<String, CoreError> {
        let sock = self.vm_dir(name).join("qmp.sock");
        let stream = tokio::time::timeout(Duration::from_secs(3), UnixStream::connect(&sock))
            .await
            .map_err(|_| CoreError::internal("qmp connect timed out"))?
            .map_err(|e| CoreError::internal(format!("qmp connect: {e}")))?;
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();

        // Greeting, then negotiate capabilities, then the command.
        read_qmp_line(&mut lines).await?;
        qmp_send(&mut writer, r#"{"execute":"qmp_capabilities"}"#).await?;
        read_qmp_line(&mut lines).await?;
        qmp_send(&mut writer, &format!(r#"{{"execute":"{command}"}}"#)).await?;
        let reply = read_qmp_line(&mut lines).await?;

        if command == "query-status" {
            core::parse_qmp_status(&reply)
                .ok_or_else(|| CoreError::internal(format!("unexpected qmp reply: {reply}")))
        } else {
            let v: Value = serde_json::from_str(&reply)
                .map_err(|_| CoreError::internal(format!("unexpected qmp reply: {reply}")))?;
            if let Some(err) = v.get("error") {
                return Err(CoreError::internal(format!("qmp {command}: {err}")));
            }
            Ok(reply)
        }
    }

    /// QMP rides a unix socket (tokio has no equivalent on Windows), so
    /// there it reports unsupported; `probe_state` then falls back to the
    /// pidfile and `terminate` stops the process.
    #[cfg(not(unix))]
    pub async fn qmp(&self, _name: &str, _command: &str) -> Result<String, CoreError> {
        Err(CoreError::internal(
            "QMP needs unix sockets, unavailable on this platform",
        ))
    }

    /// Launch a daemonized QEMU for `spec`/`record`. With `-daemonize`
    /// the foreground process exits once the guest is initialized, so
    /// `spawn().wait()` returning 0 means the VM is up; nonzero carries
    /// QEMU's stderr. `vnc_password` lands in `<vm_dir>/vnc.password`
    /// (0600) — QEMU reads it through `-object secret`/`password-secret`,
    /// so the VNC listener is authenticated from the start and the secret
    /// never appears in argv or a process listing.
    pub async fn launch(
        &self,
        hv: &Hypervisor,
        spec: &VmSpec,
        image_path: &Path,
        vnc_display: u16,
        ssh_port: u16,
        vnc_password: &str,
    ) -> Result<u32, CoreError> {
        let vm_dir = self.vm_dir(&spec.name);
        let disk_path = vm_dir.join("data.qcow2");

        // QEMU's `password-secret` reads this at startup — write it before
        // spawning, owner-only, inside the already-0700 vm dir.
        let pw_file = vm_dir.join("vnc.password");
        tokio::fs::write(&pw_file, vnc_password)
            .await
            .map_err(|e| CoreError::internal(format!("write {}: {e}", pw_file.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                tokio::fs::set_permissions(&pw_file, std::fs::Permissions::from_mode(0o600)).await;
        }

        let argv = core::qemu_argv(
            spec,
            &core::LaunchPlan {
                qemu_bin: &hv.qemu_bin,
                accel: &hv.accel,
                image_path,
                disk_path: &disk_path,
                vm_dir: &vm_dir,
                vnc_display,
                ssh_port,
            },
        );
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(std::process::Stdio::null())
            // stderr carries QEMU's failure reason; stdout is noise.
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let out = cmd
            .output()
            .await
            .map_err(|e| CoreError::internal(format!("spawn qemu: {e}")))?;
        if !out.status.success() {
            return Err(CoreError::internal(format!(
                "qemu exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        self.read_pid(&spec.name)
            .await
            .ok_or_else(|| CoreError::internal("qemu daemonized but wrote no pidfile"))
    }

    /// `qemu-img create -f qcow2 <path> <size>G` — skipped when the file
    /// already exists (start/relaunch after a stop keeps its disk).
    pub async fn create_disk(&self, hv: &Hypervisor, spec: &VmSpec) -> Result<(), CoreError> {
        let disk = self.vm_dir(&spec.name).join("data.qcow2");
        if disk.exists() {
            return Ok(());
        }
        let out = tokio::process::Command::new(&hv.qemu_img_bin)
            .args([
                "create",
                "-f",
                "qcow2",
                &disk.display().to_string(),
                &format!("{}G", spec.disk_gb),
            ])
            .output()
            .await
            .map_err(|e| CoreError::internal(format!("spawn qemu-img: {e}")))?;
        if !out.status.success() {
            return Err(CoreError::internal(format!(
                "qemu-img exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    /// Fetch `spec.image_url` into the image cache, streaming with the
    /// byte cap, sha256-verified. A cached file with a matching digest
    /// is reused without a download. Returns `(path, actual_sha256)`.
    pub async fn fetch_image(&self, spec: &VmSpec) -> Result<(PathBuf, String), CoreError> {
        let dest = self.image_path(&Self::image_key(spec));
        tokio::fs::create_dir_all(dest.parent().expect("image_path has a parent"))
            .await
            .map_err(|e| CoreError::internal(format!("create images dir: {e}")))?;

        // Cache hit: verify the pinned digest when we have one — a
        // corrupt cache file must redownload, not boot.
        // Streamed hash: images run to 2 GiB, so never read one whole into
        // memory. Downloads land at a temp path and are renamed in only
        // once complete + verified, so a cache file is never truncated.
        if let Ok((actual, len)) = hash_file(&dest).await {
            if spec.image_sha256.as_deref() == Some(actual.as_str())
                || (spec.image_sha256.is_none() && len > 0)
            {
                return Ok((dest, actual));
            }
            let _ = tokio::fs::remove_file(&dest).await;
        }
        let tmp = TmpFile::new(dest.with_extension(format!(
            "part-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        )));

        let mut hasher = Sha256::new();
        let mut written: u64 = 0;
        if spec.image_url.starts_with("file://") || spec.image_url.starts_with('/') {
            let src = spec
                .image_url
                .strip_prefix("file://")
                .unwrap_or(&spec.image_url);
            let mut src = tokio::fs::File::open(src)
                .await
                .map_err(|e| CoreError::internal(format!("open {src}: {e}")))?;
            let mut out = tokio::fs::File::create(tmp.path()).await.map_err(|e| {
                CoreError::internal(format!("create {}: {e}", tmp.path().display()))
            })?;
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = src
                    .read(&mut buf)
                    .await
                    .map_err(|e| CoreError::internal(format!("read image: {e}")))?;
                if n == 0 {
                    break;
                }
                written += n as u64;
                if written > MAX_IMAGE_BYTES {
                    return Err(CoreError::invalid("image exceeds the 2 GiB cap"));
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])
                    .await
                    .map_err(|e| CoreError::internal(format!("write image: {e}")))?;
            }
            out.flush()
                .await
                .map_err(|e| CoreError::internal(format!("flush image: {e}")))?;
        } else {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(600))
                .build()
                .map_err(|e| CoreError::internal(format!("http client: {e}")))?;
            let mut resp = client
                .get(&spec.image_url)
                .send()
                .await
                .map_err(|e| CoreError::internal(format!("fetch {}: {e}", spec.image_url)))?
                .error_for_status()
                .map_err(|e| CoreError::internal(format!("fetch {}: {e}", spec.image_url)))?;
            let mut out = tokio::fs::File::create(tmp.path()).await.map_err(|e| {
                CoreError::internal(format!("create {}: {e}", tmp.path().display()))
            })?;
            loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        written += chunk.len() as u64;
                        if written > MAX_IMAGE_BYTES {
                            return Err(CoreError::invalid("image exceeds the 2 GiB cap"));
                        }
                        hasher.update(&chunk);
                        out.write_all(&chunk)
                            .await
                            .map_err(|e| CoreError::internal(format!("write image: {e}")))?;
                    }
                    Ok(None) => break,
                    Err(e) => {
                        return Err(CoreError::internal(format!("download image: {e}")));
                    }
                }
            }
            out.flush()
                .await
                .map_err(|e| CoreError::internal(format!("flush image: {e}")))?;
        }

        let actual = {
            use std::fmt::Write;
            let mut hex = String::with_capacity(64);
            for b in hasher.finalize() {
                let _ = write!(hex, "{b:02x}");
            }
            hex
        };
        if let Some(expected) = &spec.image_sha256
            && &actual != expected
        {
            return Err(CoreError::invalid(format!(
                "image sha256 mismatch — expected {expected}, got {actual}"
            )));
        }
        tokio::fs::rename(tmp.path(), &dest)
            .await
            .map_err(|e| CoreError::internal(format!("cache image {}: {e}", dest.display())))?;
        tmp.disarm();
        Ok((dest, actual))
    }

    /// Power the VM off: `system_powerdown`, or `quit` when `force`.
    /// Best-effort — a dead socket/pid still reports `stopped`.
    pub async fn stop(&self, name: &str, force: bool) -> Result<String, CoreError> {
        let cmd = if force { "quit" } else { "system_powerdown" };
        match self.qmp(name, cmd).await {
            Ok(_) => Ok(if force { "quit" } else { "powering down" }.to_string()),
            Err(e) => {
                if self.probe_state(name).await == "stopped" {
                    Ok("stopped".to_string())
                } else {
                    Err(e)
                }
            }
        }
    }

    /// A free loopback port for the ssh hostfwd.
    pub fn free_tcp_port() -> Result<u16, CoreError> {
        TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .map_err(|e| CoreError::internal(format!("allocate port: {e}")))
    }

    /// A free VNC display index — first `5900+n` that's bindable and not
    /// already claimed by another VM record.
    pub fn free_vnc_display(in_use: &HashSet<u16>) -> Result<u16, CoreError> {
        for display in 0..32u16 {
            if in_use.contains(&display) {
                continue;
            }
            if TcpListener::bind(("127.0.0.1", 5900 + display)).is_ok() {
                return Ok(display);
            }
        }
        Err(CoreError::internal("no free VNC display in 5900..5932"))
    }
}

/// What `localvm.detect` reports.
#[derive(Debug)]
pub struct DetectResult {
    pub qemu_bin: Option<PathBuf>,
    pub qemu_img_bin: Option<PathBuf>,
    pub accel: String,
    pub arch: String,
    /// The shell command that installs QEMU, when one is known for this
    /// host and QEMU is missing.
    pub fix_command: Option<String>,
}

/// QEMU's per-arch binary suffix (`x86_64`, `aarch64`, …).
fn qemu_arch(arch: &str) -> &str {
    arch
}

/// A `qemu-system-*` process on the host that no known [`VmRecord`]'s
/// pidfile points at — i.e. nothing `localvm.deploy`/`adopt` already
/// tracks. Fields are best-effort parses of argv; unparsed ones are
/// `None`, never guessed.
#[derive(Debug, Clone)]
pub struct DiscoveredVm {
    pub pid: u32,
    pub hypervisor: VmHypervisor,
    pub name: Option<String>,
    pub cpus: Option<u32>,
    pub memory_mb: Option<u32>,
    pub disk_path: Option<PathBuf>,
    pub ssh_port: Option<u16>,
    pub raw_cmdline: String,
}

/// The hypervisor family of a process surfaced by `localvm.discover`.
/// VMware Fusion uses the `vmware-vmx` worker for a running guest; the
/// process's final `.vmx` argument is enough to name it without opening its
/// configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmHypervisor {
    Qemu,
    VmwareFusion,
}

impl VmHypervisor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qemu => "qemu",
            Self::VmwareFusion => "vmware_fusion",
        }
    }
}

/// Every supported local VM process on the host, with its full command line.
/// Best-effort: a process that disappears mid-scan is just skipped.
#[cfg(target_os = "linux")]
async fn all_vm_processes() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir("/proc").await else {
        return out;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Some(cmd) = process_cmdline(pid).await
            && is_vm_process_cmdline(&cmd)
        {
            out.push((pid, cmd));
        }
    }
    out
}

#[cfg(not(target_os = "linux"))]
async fn all_vm_processes() -> Vec<(u32, String)> {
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
            is_vm_process_cmdline(cmd).then(|| (pid, cmd.to_string()))
        })
        .collect()
}

/// Whether a command line names a QEMU system process or VMware Fusion's
/// per-guest `vmware-vmx` worker. Checks every whitespace-separated token
/// (not just the first) so a real QEMU binary invoked directly and a shebang
/// test stub both match.
fn is_vm_process_cmdline(cmdline: &str) -> bool {
    is_qemu_system_cmdline(cmdline) || is_vmware_vmx_cmdline(cmdline)
}

fn is_qemu_system_cmdline(cmdline: &str) -> bool {
    cmdline.split(char::is_whitespace).any(|tok| {
        tok.rsplit('/')
            .next()
            .unwrap_or(tok)
            .starts_with("qemu-system-")
    })
}

fn is_vmware_vmx_cmdline(cmdline: &str) -> bool {
    cmdline
        .split(char::is_whitespace)
        .any(|tok| tok.rsplit('/').next().unwrap_or(tok) == "vmware-vmx")
}

fn discovered_vm(pid: u32, cmd: String) -> Option<DiscoveredVm> {
    if is_qemu_system_cmdline(&cmd) {
        return Some(DiscoveredVm {
            pid,
            hypervisor: VmHypervisor::Qemu,
            name: parse_arg(&cmd, "-name").map(|s| s.split(',').next().unwrap_or(&s).to_string()),
            cpus: parse_arg(&cmd, "-smp")
                .and_then(|s| s.split(',').next().and_then(|n| n.parse().ok())),
            memory_mb: parse_arg(&cmd, "-m")
                .and_then(|s| s.trim_end_matches(['M', 'm']).parse().ok()),
            disk_path: parse_arg(&cmd, "-drive").and_then(|s| {
                s.split(',')
                    .find_map(|kv| kv.strip_prefix("file="))
                    .map(PathBuf::from)
            }),
            ssh_port: parse_hostfwd_ssh_port(&cmd),
            raw_cmdline: cmd,
        });
    }

    is_vmware_vmx_cmdline(&cmd).then(|| DiscoveredVm {
        pid,
        hypervisor: VmHypervisor::VmwareFusion,
        name: vmware_vmx_path(&cmd)
            .and_then(|path| Path::new(path).file_stem())
            .map(|name| name.to_string_lossy().into_owned()),
        // VMware keeps these values in the .vmx file rather than argv. Do
        // not read configuration files merely to populate optional hints.
        cpus: None,
        memory_mb: None,
        disk_path: None,
        ssh_port: None,
        raw_cmdline: cmd,
    })
}

/// The final argument to VMware Fusion's `vmware-vmx` worker is normally an
/// absolute `.vmx` path. `ps` renders argv as a single string, so preserving
/// the last absolute-path argument retains spaces in VM bundle names.
fn vmware_vmx_path(cmdline: &str) -> Option<&str> {
    cmdline
        .rfind(" /")
        .map(|start| &cmdline[start + 1..])
        .filter(|path| path.ends_with(".vmx"))
        .or_else(|| {
            cmdline
                .split_whitespace()
                .rev()
                .find(|token| token.ends_with(".vmx"))
        })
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

/// `env` override first, else search `PATH` for an executable file.
fn env_or_path(env: &str, bin: &str) -> Option<PathBuf> {
    if let Ok(v) = std::env::var(env) {
        let p = PathBuf::from(v);
        if p.is_file() {
            return Some(p);
        }
    }
    which(bin)
}

fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(bin);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.is_file()
        && p.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

/// `/dev/kvm` openable for read+write — the only accel we enable
/// automatically. TCG is always available as the fallback.
fn kvm_usable() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

/// Signal-0 existence probe — no signal delivered. Non-unix hosts get
/// a conservative "alive": `probe_state` asks QMP first, so this only
/// runs when the socket already failed to answer, and a stale pidfile
/// there reports `unknown` (which the UI renders) rather than a wrong
/// `stopped`.
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    true
}

/// The process's full command line (NUL-separated args joined by spaces),
/// or `None` when it can't be read. `/proc` on Linux, `ps` elsewhere.
#[cfg(unix)]
async fn process_cmdline(pid: u32) -> Option<String> {
    if let Ok(raw) = tokio::fs::read(format!("/proc/{pid}/cmdline")).await {
        let text = raw
            .split(|b| *b == 0)
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        return (!text.trim().is_empty()).then_some(text);
    }
    let out = tokio::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

#[cfg(not(unix))]
async fn process_cmdline(_pid: u32) -> Option<String> {
    None
}

/// `kill(pid, sig)` — the same libc symbol `pid_alive` probes with.
#[cfg(unix)]
fn signal_pid(pid: u32, sig: i32) {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        kill(pid as i32, sig);
    }
}

#[cfg(not(unix))]
fn signal_pid(_pid: u32, _sig: i32) {}

/// Temp download file that deletes itself on drop (any error path, cancel,
/// or panic) unless `disarm`ed after the rename into the cache.
struct TmpFile {
    path: PathBuf,
    armed: bool,
}

impl TmpFile {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TmpFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// sha256 + length of a file, streamed in 256 KiB chunks.
async fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    use std::fmt::Write;
    let mut f = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut len = 0u64;
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        len += n as u64;
        hasher.update(&buf[..n]);
    }
    let mut hex = String::with_capacity(64);
    for b in hasher.finalize() {
        let _ = write!(hex, "{b:02x}");
    }
    Ok((hex, len))
}

#[cfg(unix)]
async fn qmp_send(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    cmd: &str,
) -> Result<(), CoreError> {
    writer
        .write_all(cmd.as_bytes())
        .await
        .map_err(|e| CoreError::internal(format!("qmp write: {e}")))?;
    writer
        .write_all(b"\n")
        .await
        .map_err(|e| CoreError::internal(format!("qmp write: {e}")))
}

#[cfg(unix)]
/// Read QMP lines until one carries a `return`/`error` field — async
/// event lines (`{"QMP":…}` greeting excepted) are skipped. Bounded by
/// a timeout and a line count so a chatty VM can't stall a call.
async fn read_qmp_line(
    lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
) -> Result<String, CoreError> {
    for _ in 0..16 {
        let line = tokio::time::timeout(Duration::from_secs(3), lines.next_line())
            .await
            .map_err(|_| CoreError::internal("qmp read timed out"))?
            .map_err(|e| CoreError::internal(format!("qmp read: {e}")))?
            .ok_or_else(|| CoreError::internal("qmp socket closed"))?;
        let v: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("QMP").is_some() || v.get("return").is_some() || v.get("error").is_some() {
            return Ok(line);
        }
    }
    Err(CoreError::internal("qmp: no reply within 16 lines"))
}

/// Shared by the capability shells: map a core error onto the wire type.
pub fn cerr(e: CoreError) -> remotease_registry::CapabilityError {
    use remotease_registry::CapabilityError;
    match e {
        CoreError::InvalidInput(m) => CapabilityError::InvalidInput(m),
        CoreError::NotFound(m) => CapabilityError::NotFound(m),
        CoreError::Internal(m) => CapabilityError::Internal(m),
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    #[test]
    fn identifies_a_qemu_system_process_and_parses_its_hints() {
        let vm = discovered_vm(
            42,
            "/usr/bin/qemu-system-aarch64 -name dev,process=dev -smp 4 -m 2048 -drive file=/tmp/dev.qcow2,if=virtio -netdev user,id=n,hostfwd=tcp::2222-:22"
                .into(),
        )
        .expect("qemu should be discovered");

        assert_eq!(vm.hypervisor, VmHypervisor::Qemu);
        assert_eq!(vm.name.as_deref(), Some("dev"));
        assert_eq!(vm.cpus, Some(4));
        assert_eq!(vm.memory_mb, Some(2048));
        assert_eq!(vm.disk_path, Some(PathBuf::from("/tmp/dev.qcow2")));
        assert_eq!(vm.ssh_port, Some(2222));
    }

    #[test]
    fn identifies_vmware_fusion_and_keeps_spaces_in_the_vmx_name() {
        let vm = discovered_vm(
            1615,
            "/Applications/VMware Fusion.app/Contents/Library/vmware-vmx -E en /Users/me/Virtual Machines.localized/Ubuntu 64-bit Arm 24.04.4.vmwarevm/Ubuntu 64-bit Arm 24.04.4.vmx"
                .into(),
        )
        .expect("VMware Fusion worker should be discovered");

        assert_eq!(vm.hypervisor, VmHypervisor::VmwareFusion);
        assert_eq!(vm.name.as_deref(), Some("Ubuntu 64-bit Arm 24.04.4"));
        assert_eq!(vm.cpus, None);
        assert_eq!(vm.memory_mb, None);
        assert!(is_vm_process_cmdline(&vm.raw_cmdline));
    }

    #[test]
    fn does_not_treat_the_vmware_gui_as_a_guest_process() {
        assert!(!is_vmware_vmx_cmdline(
            "/Applications/VMware Fusion.app/Contents/MacOS/VMware Fusion"
        ));
        assert!(is_vmware_vmx_cmdline(
            "/Applications/VMware Fusion.app/Contents/Library/vmware-vmx -E en guest.vmx"
        ));
    }
}

#[cfg(all(test, unix))]
mod pid_tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    /// Reap the child on a thread so a killed process disappears instead of
    /// lingering as a zombie that `kill(pid, 0)` still reports alive.
    fn reaped(mut child: Child) -> u32 {
        let pid = child.id();
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        pid
    }

    fn alive(pid: u32) -> bool {
        pid_alive(pid)
    }

    async fn host_with_pidfile(contents: &str) -> (tempfile::TempDir, Host) {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path().to_path_buf());
        tokio::fs::create_dir_all(host.vm_dir("vm1")).await.unwrap();
        tokio::fs::write(host.vm_dir("vm1").join("qemu.pid"), contents)
            .await
            .unwrap();
        (dir, host)
    }

    #[tokio::test]
    async fn pidfile_values_that_would_signal_a_group_are_rejected() {
        // 0 = our own process group, 1 = init, > i32::MAX wraps negative
        // (4294967295 == -1 == "every process we may signal").
        for bad in [
            "0",
            "1",
            "2147483648",
            "4294967295",
            "-5",
            "abc",
            "",
            "12 34",
        ] {
            let (_d, host) = host_with_pidfile(bad).await;
            assert_eq!(host.read_pid("vm1").await, None, "pidfile {bad:?}");
            // And terminate/probe treat it as "no VM process" without
            // signalling anything (the test process surviving proves it).
            assert!(host.terminate("vm1").await, "pidfile {bad:?}");
            assert_eq!(host.probe_state("vm1").await, "stopped");
        }
        let (_d, host) = host_with_pidfile("4242\n").await;
        assert_eq!(host.read_pid("vm1").await, Some(4242));
    }

    #[tokio::test]
    async fn a_stale_pidfile_pointing_at_an_unrelated_process_is_left_alone() {
        let victim = Command::new("sleep")
            .arg("60")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = reaped(victim);
        let (_d, host) = host_with_pidfile(&pid.to_string()).await;

        // The pid is alive, but it is not this VM's QEMU.
        assert_eq!(host.probe_state("vm1").await, "stopped");
        assert!(host.terminate("vm1").await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(alive(pid), "an unrelated process must not be signalled");
        signal_pid(pid, 9);
    }

    #[tokio::test]
    async fn terminate_stops_the_vms_own_process() {
        let (_d, host) = host_with_pidfile("0").await;
        // A process whose command line names this VM's directory, as
        // QEMU's does through `-pidfile <vm_dir>/qemu.pid`.
        let pidfile = host.vm_dir("vm1").join("qemu.pid");
        let child = Command::new("sh")
            .args(["-c", "sleep 60; : \"$0\""])
            .arg(&pidfile)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = reaped(child);
        tokio::fs::write(&pidfile, pid.to_string()).await.unwrap();
        // Give `sh` a moment to exec so /proc shows its final args.
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(host.probe_state("vm1").await, "unknown");
        assert!(host.terminate("vm1").await);
        assert!(!alive(pid));
        assert_eq!(host.probe_state("vm1").await, "stopped");
    }
}

#[cfg(test)]
mod fetch_tests {
    use super::*;
    use crate::core::ImageKind;
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};

    fn sha(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn spec(url: &str, sha256: Option<String>) -> VmSpec {
        VmSpec {
            name: "vm1".into(),
            cpus: 1,
            memory_mb: 512,
            disk_gb: 1,
            image_url: url.into(),
            image_sha256: sha256,
            image_kind: ImageKind::Iso,
        }
    }

    fn leftovers(host: &Host) -> Vec<String> {
        let dir = host.root().join("images");
        std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// One-shot HTTP server: answers every request with `response`.
    fn serve(response: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(&response);
            }
        });
        format!("http://127.0.0.1:{port}/img.iso")
    }

    #[tokio::test]
    async fn digest_mismatch_is_rejected_and_leaves_nothing_cached() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path().join("data"));
        let src = dir.path().join("a.iso");
        std::fs::write(&src, b"real image").unwrap();
        let want = sha(b"some other image");
        let err = host
            .fetch_image(&spec(src.to_str().unwrap(), Some(want)))
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("sha256 mismatch"), "{err:?}");
        assert_eq!(leftovers(&host), Vec::<String>::new(), "no .part, no cache");
    }

    #[tokio::test]
    async fn a_verified_image_is_cached_and_reused_without_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path().join("data"));
        let src = dir.path().join("a.iso");
        std::fs::write(&src, b"real image").unwrap();
        let s = spec(src.to_str().unwrap(), Some(sha(b"real image")));
        let (path, actual) = host.fetch_image(&s).await.unwrap();
        assert_eq!(actual, sha(b"real image"));
        assert_eq!(std::fs::read(&path).unwrap(), b"real image");

        std::fs::remove_file(&src).unwrap();
        let (again, _) = host.fetch_image(&s).await.unwrap();
        assert_eq!(again, path, "cache hit must not need the source");
        assert_eq!(leftovers(&host).len(), 1);
    }

    #[tokio::test]
    async fn a_corrupt_cache_entry_is_replaced_not_booted() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path().join("data"));
        let src = dir.path().join("a.iso");
        std::fs::write(&src, b"real image").unwrap();
        let s = spec(src.to_str().unwrap(), Some(sha(b"real image")));
        let (path, _) = host.fetch_image(&s).await.unwrap();
        std::fs::write(&path, b"bit rot").unwrap();
        let (path, _) = host.fetch_image(&s).await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"real image");
    }

    #[tokio::test]
    async fn an_empty_unpinned_cache_file_is_refetched() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path().join("data"));
        let src = dir.path().join("a.iso");
        std::fs::write(&src, b"real image").unwrap();
        let s = spec(src.to_str().unwrap(), None);
        let cached = host.image_path(&Host::image_key(&s));
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, b"").unwrap();
        let (path, _) = host.fetch_image(&s).await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"real image");
    }

    #[tokio::test]
    async fn a_missing_local_source_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path().join("data"));
        let err = host
            .fetch_image(&spec("/nonexistent/x.iso", None))
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("open"), "{err:?}");
        assert_eq!(leftovers(&host), Vec::<String>::new());
    }

    #[tokio::test]
    async fn http_errors_and_cut_off_downloads_leave_no_partial_image() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path().join("data"));

        let not_found = serve(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        );
        let err = host.fetch_image(&spec(&not_found, None)).await.unwrap_err();
        assert!(format!("{err:?}").contains("404"), "{err:?}");

        // Promises 1000 bytes, delivers 10, hangs up.
        let cut = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n0123456789"
                .to_vec(),
        );
        let err = host.fetch_image(&spec(&cut, None)).await.unwrap_err();
        assert!(format!("{err:?}").contains("download image"), "{err:?}");

        assert_eq!(
            leftovers(&host),
            Vec::<String>::new(),
            "no truncated cache file"
        );
    }

    #[test]
    fn vnc_display_skips_claimed_and_busy_ports() {
        let first = Host::free_vnc_display(&HashSet::new()).unwrap();
        let next = Host::free_vnc_display(&HashSet::from([first])).unwrap();
        assert_ne!(first, next);
        // A port that is actually bound is skipped too.
        if let Ok(l) = TcpListener::bind(("127.0.0.1", 5900 + first)) {
            let after = Host::free_vnc_display(&HashSet::new()).unwrap();
            assert_ne!(after, first);
            drop(l);
        }
        // Everything claimed: a clear error, not a wrapped index.
        let all: HashSet<u16> = (0..32).collect();
        assert!(Host::free_vnc_display(&all).is_err());
    }
}

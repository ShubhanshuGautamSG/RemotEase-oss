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

    // ----- lifecycle -----

    /// The pid the VM's QEMU daemon runs as, from the pidfile QEMU
    /// writes on `-daemonize`. `None` when the file is absent/unreadable.
    pub async fn read_pid(&self, name: &str) -> Option<u32> {
        tokio::fs::read_to_string(self.vm_dir(name).join("qemu.pid"))
            .await
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    }

    /// Last-resort stop for a VM whose QMP socket doesn't answer: SIGTERM
    /// its pidfile process, then SIGKILL if it's still alive after a few
    /// seconds. Returns whether the VM ended up stopped.
    pub async fn terminate(&self, name: &str) -> bool {
        let Some(pid) = self.read_pid(name).await else {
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
            Err(_) => match self.read_pid(name).await {
                Some(pid) if pid_alive(pid) => "unknown".to_string(),
                _ => "stopped".to_string(),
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

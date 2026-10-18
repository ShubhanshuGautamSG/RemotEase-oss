//! `cli.status` / `cli.bootstrap` — managed agent-CLI install on the host.
//!
//! `cli.bootstrap` downloads the pinned standalone Node.js dist (URL +
//! SHA256 from [`crate::node_dist`]) into `<data-dir>/runtime/node/` — but
//! only when the managed node is absent — then runs
//! `<managed>/npm install -g <pkg> --prefix <data-dir>/runtime/cli` so CLI
//! binaries land in `<data-dir>/runtime/cli/bin`. The layout is the
//! contract `remotease-shell`'s `cli_search_path` prepends to a
//! spawned shell's PATH — keep the two in sync.
//!
//! The install runs as a durable job (`flags.long_running`), approval-gated
//! on first use per CLI: the job's `install` step is a destructive step,
//! so a `requires_approval` job parks at `AwaitingApproval` before any
//! download or npm write. Nothing here touches secrets — the downloaded
//! bytes come only from the pinned URL and are verified before extraction
//! (tempdir-then-rename: a corrupt or truncated artifact never leaves a
//! half-installed prefix).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::node_dist::{self, ArchiveKind, NodeDist};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn invalid(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::InvalidInput(msg.into())
}

/// `<data-dir>/runtime` — everything `cli.bootstrap` manages lives here.
pub fn runtime_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("runtime")
}

/// The managed node prefix (`<runtime>/node`). Unix archives extract to
/// `node/bin/node`; the Windows zip keeps `node.exe` at the prefix root.
pub fn node_dir(runtime: &Path) -> PathBuf {
    runtime.join("node")
}

/// The managed CLI install prefix (`<runtime>/cli`).
pub fn cli_prefix(runtime: &Path) -> PathBuf {
    runtime.join("cli")
}

#[cfg(unix)]
/// `bin/` under the managed node prefix.
pub fn node_bin_dir(runtime: &Path) -> PathBuf {
    node_dir(runtime).join("bin")
}

#[cfg(not(unix))]
/// The node zip puts `node.exe`/`npm.cmd` at the prefix root.
pub fn node_bin_dir(runtime: &Path) -> PathBuf {
    node_dir(runtime)
}

#[cfg(unix)]
/// `bin/` under the managed CLI prefix — where `npm -g` links shims.
pub fn cli_bin_dir(runtime: &Path) -> PathBuf {
    cli_prefix(runtime).join("bin")
}

#[cfg(not(unix))]
/// npm `-g` shims land at the prefix root on Windows.
pub fn cli_bin_dir(runtime: &Path) -> PathBuf {
    cli_prefix(runtime)
}

#[cfg(unix)]
const NODE_BIN: &str = "node";
#[cfg(not(unix))]
const NODE_BIN: &str = "node.exe";
#[cfg(unix)]
const NPM_BIN: &str = "npm";
#[cfg(not(unix))]
const NPM_BIN: &str = "npm.cmd";

fn node_exe(runtime: &Path) -> PathBuf {
    node_bin_dir(runtime).join(NODE_BIN)
}

/// The PATH fragment the bootstrap's own `npm` runs under — managed node
/// first, then the caller's PATH. Same ordering rule the shell prelude
/// follows (`remotease-shell` keeps its own copy of this two-dir layout).
pub fn cli_search_path(runtime: &Path, base: Option<OsString>) -> OsString {
    let mut dirs = vec![node_bin_dir(runtime), cli_bin_dir(runtime)];
    if let Some(base) = base {
        dirs.extend(std::env::split_paths(&base));
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

/// CLIs `cli.bootstrap` can install — npm packages only. `aider` is
/// pip-installed and `devin` ships its own installer, so neither is
/// managed here; the shell keeps showing their manual install hints.
struct ManagedCli {
    /// The `cli.bootstrap{cli}` argument and `cli.status` key.
    name: &'static str,
    /// Binary name probed in `cli/bin` and on PATH.
    binary: &'static str,
    /// The npm spec `npm install -g` fetches — pinned to an exact,
    /// already-published version: installs stay reproducible and a
    /// just-shipped upstream release can't be pulled in unvetted.
    npm_package: &'static str,
}

const MANAGED_CLIS: &[ManagedCli] = &[
    ManagedCli {
        name: "claude",
        binary: "claude",
        npm_package: "@anthropic-ai/claude-code@2.1.283",
    },
    ManagedCli {
        name: "codex",
        binary: "codex",
        npm_package: "@openai/codex@0.157.1",
    },
    ManagedCli {
        name: "gemini",
        binary: "gemini",
        npm_package: "@google/gemini-cli@0.61.0",
    },
];

/// Every CLI `cli.status` reports — managed or not.
const PROBED_CLIS: &[&str] = &["claude", "devin", "aider", "codex", "gemini"];

/// Resolve the platform data dir for the `cli.*` caps: the explicit
/// override when the server wires one, else the managed root
/// `<home>/.remotease` (`home` = `REMOTEASE_HOME` in tests, `dirs::home_dir()`
/// otherwise — the same convention the `sys.*` file caps use).
fn resolve_data_dir(
    home: &Option<PathBuf>,
    data_dir: &Option<PathBuf>,
) -> Result<PathBuf, CapabilityError> {
    data_dir
        .clone()
        .or_else(|| {
            home.clone()
                .or_else(dirs::home_dir)
                .map(|h| h.join(".remotease"))
        })
        .ok_or_else(|| internal("cannot determine the platform data dir"))
}

/// Is `name` runnable in `dir`, or locatable under `search`
/// (a PATH-style list; `None` = process PATH)?
fn cli_present(runtime: &Path, name: &str, search: Option<&OsStr>) -> bool {
    let dir = cli_bin_dir(runtime);
    if exe_candidates(&dir, name).iter().any(|p| is_executable(p)) {
        return true;
    }
    let Some(search) = search
        .map(OsString::from)
        .or_else(|| std::env::var_os("PATH"))
    else {
        return false;
    };
    std::env::split_paths(&search)
        .flat_map(|d| exe_candidates(&d, name))
        .any(|p| is_executable(&p))
}

#[cfg(unix)]
fn exe_candidates(dir: &Path, name: &str) -> Vec<PathBuf> {
    vec![dir.join(name)]
}

#[cfg(not(unix))]
fn exe_candidates(dir: &Path, name: &str) -> Vec<PathBuf> {
    ["", ".exe", ".cmd", ".bat"]
        .iter()
        .map(|ext| dir.join(format!("{name}{ext}")))
        .collect()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file()
        && fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// `cli.status{}` → `{node, clis:{claude,devin,aider,codex,gemini}}` —
/// reports the managed prefix and PATH state; installs nothing.
pub struct CliStatusCapability {
    /// Explicit platform data dir (server wiring / tests). `None` derives
    /// `<home>/.remotease`.
    data_dir: Option<PathBuf>,
    home: Option<PathBuf>,
    /// PATH override for the probe (tests guarantee "absent"); `None` =
    /// process PATH.
    search_path: Option<OsString>,
}

impl CliStatusCapability {
    /// Status over an explicit data dir.
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
            home: None,
            search_path: None,
        }
    }

    /// The registered form: explicit `data_dir` when the server knows it,
    /// else the `home`-derived managed root.
    pub(crate) fn managed(home: Option<PathBuf>, data_dir: Option<PathBuf>) -> Self {
        Self {
            data_dir,
            home,
            search_path: None,
        }
    }

    /// Pin the PATH the probe scans (tests pass an empty dir).
    pub fn with_search_path(mut self, search_path: OsString) -> Self {
        self.search_path = Some(search_path);
        self
    }
}

#[async_trait]
impl Capability for CliStatusCapability {
    fn name(&self) -> &'static str {
        "cli.status"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "node": { "type": "boolean" },
                    "clis": {
                        "type": "object",
                        "properties": {
                            "claude": { "type": "boolean" },
                            "devin": { "type": "boolean" },
                            "aider": { "type": "boolean" },
                            "codex": { "type": "boolean" },
                            "gemini": { "type": "boolean" }
                        },
                        "required": ["claude", "devin", "aider", "codex", "gemini"]
                    }
                },
                "required": ["node", "clis"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let _ = ctx;
        let data_dir = resolve_data_dir(&self.home, &self.data_dir)?;
        let runtime = runtime_dir(&data_dir);
        let search_path = self.search_path.clone();
        // Directory probes are blocking syscalls — keep them off the
        // runtime threads.
        tokio::task::spawn_blocking(move || {
            let node = is_executable(&node_exe(&runtime)) || {
                let search = search_path.clone().or_else(|| std::env::var_os("PATH"));
                search.is_some_and(|s| {
                    std::env::split_paths(&s)
                        .flat_map(|d| exe_candidates(&d, "node"))
                        .any(|p| is_executable(&p))
                })
            };
            let mut clis = serde_json::Map::new();
            for name in PROBED_CLIS {
                clis.insert(
                    name.to_string(),
                    json!(cli_present(&runtime, name, search_path.as_deref())),
                );
            }
            Ok(json!({ "node": node, "clis": Value::Object(clis) }))
        })
        .await
        .map_err(|e| internal(format!("cli.status probe panicked: {e}")))?
    }
}

/// `cli.bootstrap{cli}` → `{job_id}` — submits the managed-install job.
///
/// `requires_approval` is set on first use per CLI: when the binary is
/// already present in the managed prefix (`<runtime>/cli/bin`) the job
/// runs straight through and just reports the version; a genuinely new
/// install parks at the `install` checkpoint for human approval. A
/// PATH-resident binary does not count — the job only short-circuits on
/// the managed binary, so anything else would run the destructive
/// install step unapproved.
pub struct CliBootstrapCapability {
    data_dir: Option<PathBuf>,
    home: Option<PathBuf>,
}

impl CliBootstrapCapability {
    /// Bootstrap into an explicit data dir.
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
            home: None,
        }
    }

    /// The registered form — see [`CliStatusCapability::managed`].
    pub(crate) fn managed(home: Option<PathBuf>, data_dir: Option<PathBuf>) -> Self {
        Self { data_dir, home }
    }
}

#[async_trait]
impl Capability for CliBootstrapCapability {
    fn name(&self) -> &'static str {
        "cli.bootstrap"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "cli": { "type": "string", "enum": ["claude", "codex", "gemini"] }
                },
                "required": ["cli"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: false,
            human_only: false,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let name = input["cli"]
            .as_str()
            .ok_or_else(|| invalid("cli must be a string"))?;
        let tool = MANAGED_CLIS
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| {
                invalid(format!(
                    "cli.bootstrap cannot install {name:?} — managed CLIs: {}",
                    MANAGED_CLIS
                        .iter()
                        .map(|t| t.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;
        let data_dir = resolve_data_dir(&self.home, &self.data_dir)?;
        // First use per CLI gates the job; a re-run on an already-installed
        // CLI is a verify-only pass and needs no approval. "Installed"
        // means the managed `cli/bin` binary alone — the job skips its
        // destructive steps only for that file, so a PATH-resident CLI
        // must still gate.
        let runtime = runtime_dir(&data_dir);
        let already = tokio::task::spawn_blocking(move || {
            exe_candidates(&cli_bin_dir(&runtime), tool.binary)
                .iter()
                .any(|p| is_executable(p))
        })
        .await
        .map_err(|e| internal(format!("cli probe panicked: {e}")))?;
        let job_id = ctx
            .jobs
            .submit(
                Arc::new(BootstrapJob {
                    cli: tool,
                    data_dir,
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    requires_approval: !already,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The durable job `cli.bootstrap` submits.
struct BootstrapJob {
    cli: &'static ManagedCli,
    data_dir: PathBuf,
}

#[async_trait]
impl JobHandler for BootstrapJob {
    /// `install` is the gate: on a `requires_approval` job (first use)
    /// `checkpoint("install")` parks the job before anything is written.
    fn destructive_steps(&self) -> Vec<String> {
        vec!["install".to_string()]
    }

    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        let runtime = runtime_dir(&self.data_dir);
        job.log(&format!("cli.bootstrap {}", self.cli.name)).await?;

        // The approval gate precedes every mutation — download included.
        job.checkpoint("install").await?;

        // Probes are blocking syscalls — keep them off the runtime.
        let bin = cli_bin_dir(&runtime).join(self.cli.binary);
        if is_executable(&bin) {
            let version = probe_version(&bin).await;
            job.log(&format!("{} already installed", self.cli.name))
                .await?;
            return Ok(json!({ "installed": true, "version": version }));
        }

        // Re-check the gate inside the job: the submit-time probe may be
        // stale, and a job that never passed an approval checkpoint must
        // not reach the download or npm writes.
        if !job.gate_passed() {
            return Err(internal("cli.bootstrap: managed install requires approval"));
        }

        if !is_executable(&node_exe(&runtime)) {
            // One node install at a time — a racing job's replace step
            // must never delete a runtime another job's npm is using.
            let _node_lock = NODE_INSTALL_LOCK.lock().await;
            // Recheck under the lock: a job that finished while we
            // waited already produced the usable runtime.
            if !is_executable(&node_exe(&runtime)) {
                let spec = node_dist::plan().ok_or_else(|| {
                    internal(format!(
                        "no pinned node dist for {}-{}",
                        std::env::consts::OS,
                        std::env::consts::ARCH
                    ))
                })?;
                job.log(&format!("downloading node v{}", spec.version))
                    .await?;
                download_node(&spec, &runtime).await?;
            }
        }

        job.log(&format!("installing {}", self.cli.npm_package))
            .await?;
        npm_install(&runtime, self.cli).await?;

        if !is_executable(&bin) {
            return Err(internal(format!(
                "npm install finished but {} is not on the managed path",
                self.cli.binary
            )));
        }
        let version = probe_version(&bin).await;
        Ok(json!({ "installed": true, "version": version }))
    }
}

/// Serializes managed-node installs: two approved bootstrap jobs on a
/// nodeless host must not both replace `runtime/node` — removing a dir
/// an npm process is mid-flight on breaks the other install.
static NODE_INSTALL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Total budget for the node dist fetch — the same bound `npm_install`
/// gets. A stalled download must error the job, not park it forever.
const NODE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// Fetch the pinned dist over HTTPS, streaming into a uniquely-named
/// `.part` file inside `runtime`, then verify + extract via
/// [`install_node_archive`]. The `.part` file is removed either way; a
/// failed install leaves no `runtime/node`.
pub async fn download_node(spec: &NodeDist, runtime: &Path) -> Result<PathBuf, CapabilityError> {
    tokio::fs::create_dir_all(runtime)
        .await
        .map_err(|e| internal(format!("create runtime dir: {e}")))?;
    // Unique name per call — concurrent bootstrap jobs must never share
    // an in-flight `.part` file. The guard deletes it on drop as well.
    let part_guard = tempfile::Builder::new()
        .prefix(".node-download-")
        .suffix(".part")
        .tempfile_in(runtime)
        .map_err(|e| internal(format!("create download temp file: {e}")))?;
    let part = part_guard.path().to_path_buf();
    let result = async {
        let client = reqwest::Client::builder()
            .timeout(NODE_DOWNLOAD_TIMEOUT)
            .build()
            .map_err(|e| internal(format!("node dist client: {e}")))?;
        let mut resp = client
            .get(spec.url)
            .send()
            .await
            .map_err(|e| internal(format!("node dist download failed: {e}")))?
            .error_for_status()
            .map_err(|e| internal(format!("node dist download failed: {e}")))?;
        // Stream the body to disk — the artifact is tens of MB and must
        // never be buffered whole in memory.
        let mut file = tokio::fs::File::create(&part)
            .await
            .map_err(|e| internal(format!("write dist archive: {e}")))?;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| internal(format!("node dist download failed: {e}")))?
        {
            file.write_all(&chunk)
                .await
                .map_err(|e| internal(format!("write dist archive: {e}")))?;
        }
        file.flush()
            .await
            .map_err(|e| internal(format!("write dist archive: {e}")))?;
        drop(file);
        // Extraction is blocking fs — keep it off the runtime threads.
        let spec = *spec;
        let part_for_install = part.clone();
        let runtime_for_install = runtime.to_path_buf();
        tokio::task::spawn_blocking(move || {
            install_node_archive(&spec, &part_for_install, &runtime_for_install)
        })
        .await
        .map_err(|e| internal(format!("node install task panicked: {e}")))?
    }
    .await;
    let _ = tokio::fs::remove_file(&part).await;
    drop(part_guard);
    result
}

/// Verify `archive`'s SHA256 against `spec` and unpack it into
/// `runtime/node` via a tempdir-then-rename: the archive extracts under a
/// scratch dir inside `runtime` (same filesystem, so the final rename is
/// atomic) and only a fully verified tree becomes the managed node dir.
/// Blocking filesystem work — callers run it under `spawn_blocking`.
pub fn install_node_archive(
    spec: &NodeDist,
    archive: &Path,
    runtime: &Path,
) -> Result<PathBuf, CapabilityError> {
    // Verify before extract — a corrupt or substituted artifact never
    // unpacks into the managed prefix.
    let mut file =
        fs::File::open(archive).map_err(|e| internal(format!("read dist archive: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)
            .map_err(|e| internal(format!("hash dist: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if !digest.eq_ignore_ascii_case(spec.sha256) {
        return Err(internal(format!(
            "node dist sha256 mismatch for {}: got {digest}",
            spec.target
        )));
    }

    fs::create_dir_all(runtime).map_err(|e| internal(format!("create runtime dir: {e}")))?;
    let stage =
        tempfile::tempdir_in(runtime).map_err(|e| internal(format!("create extract dir: {e}")))?;
    match spec.archive {
        ArchiveKind::TarGz => {
            let gz = flate2::read::GzDecoder::new(
                fs::File::open(archive).map_err(|e| internal(format!("read dist: {e}")))?,
            );
            // Archive::unpack refuses entries escaping `stage`.
            tar::Archive::new(gz)
                .unpack(stage.path())
                .map_err(|e| internal(format!("extract node dist: {e}")))?;
        }
        ArchiveKind::Zip => {
            let file = fs::File::open(archive).map_err(|e| internal(format!("read dist: {e}")))?;
            let mut zip =
                zip::ZipArchive::new(file).map_err(|e| internal(format!("read node zip: {e}")))?;
            extract_zip(&mut zip, stage.path())?;
        }
    }

    // The archive root is `node-v<ver>-<target>/`; locate it and move it
    // up to the fixed `runtime/node` the prelude points at.
    let root = fs::read_dir(stage.path())
        .map_err(|e| internal(format!("read extract dir: {e}")))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("node-v"))
        })
        .ok_or_else(|| internal("node dist archive has no node-v* root"))?;
    let target = node_dir(runtime);
    if target.exists() {
        fs::remove_dir_all(&target).map_err(|e| internal(format!("replace node dir: {e}")))?;
    }
    fs::rename(&root, &target).map_err(|e| internal(format!("install node dir: {e}")))?;
    Ok(target)
}

/// Deflate-only zip extraction with `enclosed_name` confinement —
/// entries that would escape `dest` are skipped, modes preserved on unix.
fn extract_zip(zip: &mut zip::ZipArchive<fs::File>, dest: &Path) -> Result<(), CapabilityError> {
    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| internal(format!("read zip entry: {e}")))?;
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out).map_err(|e| internal(format!("extract zip: {e}")))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| internal(format!("extract zip: {e}")))?;
        }
        let mut w = fs::File::create(&out).map_err(|e| internal(format!("extract zip: {e}")))?;
        std::io::copy(&mut entry, &mut w).map_err(|e| internal(format!("extract zip: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = entry.unix_mode() {
                // Permission bits only: an archive must never be able to
                // hand us a setuid/setgid/sticky file (RUSTSEC-2026-0367).
                fs::set_permissions(&out, fs::Permissions::from_mode(mode & 0o777))
                    .map_err(|e| internal(format!("chmod zip entry: {e}")))?;
            }
        }
    }
    Ok(())
}

/// `<managed>/npm install -g <pkg> --prefix <runtime>/cli` under the
/// managed-node PATH prelude. Long installs get a bounded 10 minutes —
/// on timeout the child is killed and reaped so an abandoned npm can't
/// keep writing the managed prefix after the job has already failed.
async fn npm_install(runtime: &Path, cli: &ManagedCli) -> Result<(), CapabilityError> {
    let npm = node_bin_dir(runtime).join(NPM_BIN);
    let prefix = cli_prefix(runtime);
    fs::create_dir_all(&prefix).map_err(|e| internal(format!("create cli prefix: {e}")))?;
    let path = cli_search_path(runtime, std::env::var_os("PATH"));
    let mut child = tokio::process::Command::new(&npm)
        .arg("install")
        .arg("-g")
        .arg(cli.npm_package)
        .arg("--prefix")
        .arg(&prefix)
        .args(["--no-audit", "--no-fund", "--loglevel=error"])
        .env("PATH", &path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // kill_on_drop is the backstop; the timeout path kills
        // explicitly so the reap happens before the job reports failure.
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| internal(format!("npm install failed to spawn: {e}")))?;
    // Drain both pipes so npm can't stall on a full buffer.
    let mut stdout_pipe = child.stdout.take().expect("stdout piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr piped");
    let drain_out = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut stdout_pipe, &mut b).await;
        b
    });
    let drain_err = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut stderr_pipe, &mut b).await;
        b
    });
    let status = match tokio::time::timeout(Duration::from_secs(600), child.wait()).await {
        Ok(res) => res.map_err(|e| internal(format!("npm install failed: {e}")))?,
        Err(_) => {
            // Kill and reap before reporting failure — an abandoned npm
            // must not keep writing the managed prefix (or race a retry).
            let _ = child.kill().await;
            let _ = child.wait().await;
            drain_out.abort();
            drain_err.abort();
            return Err(internal("npm install timed out"));
        }
    };
    let _stdout = drain_out.await.unwrap_or_default();
    let stderr_bytes = drain_err.await.unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let stderr = stderr.trim().chars().take(400).collect::<String>();
        return Err(internal(format!("npm install failed ({status}): {stderr}")));
    }
    Ok(())
}

/// `bin --version`, first stdout line, bounded — best-effort metadata for
/// the job result, never an install's success criterion.
async fn probe_version(bin: &Path) -> Option<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(bin).arg("--version").output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().chars().take(80).collect())
}

#[cfg(all(test, unix))]
mod zip_tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    fn zip_with(entries: &[(&str, u32, &[u8])]) -> fs::File {
        let mut file = tempfile::tempfile().unwrap();
        {
            let mut w = zip::ZipWriter::new(&mut file);
            for (name, mode, body) in entries {
                let opts = zip::write::SimpleFileOptions::default().unix_permissions(*mode);
                w.start_file(*name, opts).unwrap();
                w.write_all(body).unwrap();
            }
            w.finish().unwrap();
        }
        file
    }

    #[test]
    fn extraction_keeps_permission_bits_but_drops_setuid_setgid_and_sticky() {
        let file = zip_with(&[
            ("node/bin/node.exe", 0o104755, b"x"),
            ("node/plain.txt", 0o102644, b"y"),
            ("node/sticky", 0o101777, b"z"),
        ]);
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let dest = tempfile::tempdir().unwrap();
        extract_zip(&mut archive, dest.path()).unwrap();
        let mode = |p: &str| {
            fs::metadata(dest.path().join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("node/bin/node.exe"), 0o755);
        assert_eq!(mode("node/plain.txt"), 0o644);
        assert_eq!(mode("node/sticky"), 0o777);
    }

    #[test]
    fn entries_that_climb_out_of_the_destination_are_skipped() {
        let file = zip_with(&[
            ("../escape.txt", 0o100644, b"no"),
            ("node/ok.txt", 0o100644, b"yes"),
        ]);
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("stage");
        fs::create_dir_all(&dest).unwrap();
        extract_zip(&mut archive, &dest).unwrap();
        assert!(!root.path().join("escape.txt").exists());
        assert!(dest.join("node/ok.txt").is_file());
    }
}

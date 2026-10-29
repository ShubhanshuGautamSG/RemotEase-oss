//! M7 Task 4: managed agent-CLI bootstrap — `cli.status` reports the
//! managed runtime + PATH state, `cli.bootstrap` installs a pinned,
//! checksum-verified standalone node dist into `<data-dir>/runtime/` and
//! npm-installs the CLI package into the managed prefix. Tests never hit
//! the network: node archives are in-test fixtures; the real download is
//! env-gated (`REMOTEASE_E2E_NET=1`).

use std::path::Path;
use std::sync::{Arc, Mutex};

use remotease_inventory::Inventory;
use remotease_platform_caps::cli_bootstrap::{CliBootstrapCapability, CliStatusCapability};
use remotease_platform_caps::node_dist;
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, JobHandler, JobMeta, JobRun, JobsHandle, NoopJobs,
    Registry, StepStatus,
};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::json;
use tempfile::{TempDir, tempdir};

struct Harness {
    _dir: TempDir,
    ctx: Arc<CallCtx>,
}

async fn harness() -> Harness {
    harness_with_jobs(Arc::new(NoopJobs)).await
}

async fn harness_with_jobs(jobs: Arc<dyn JobsHandle>) -> Harness {
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = Arc::new(
        SecretStore::open(
            &dir.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let registry = Registry::new(inventory.clone(), secrets.clone(), Arc::new(NoopJobs));
    Harness {
        _dir: dir,
        ctx: Arc::new(CallCtx {
            actor: Actor::Human,
            registry,
            inventory,
            secrets,
            jobs,
            in_job: None,
        }),
    }
}

/// Records each submitted job's meta + handler instead of running it —
/// lets a test see the `requires_approval` `cli.bootstrap` computed and
/// then drive the handler against a stub [`JobRun`].
#[derive(Default)]
struct CapturingJobs {
    submissions: Mutex<Vec<(Arc<dyn JobHandler>, JobMeta)>>,
}

#[async_trait::async_trait]
impl JobsHandle for CapturingJobs {
    async fn submit(
        &self,
        handler: Arc<dyn JobHandler>,
        meta: JobMeta,
    ) -> Result<i64, CapabilityError> {
        self.submissions.lock().unwrap().push((handler, meta));
        Ok(self.submissions.lock().unwrap().len() as i64)
    }

    async fn approve(&self, _job_id: i64) -> Result<(), CapabilityError> {
        Ok(())
    }

    async fn active_jobs(&self, _capabilities: &[String]) -> Result<usize, CapabilityError> {
        Ok(0)
    }
}

/// A `JobRun` that records checkpoints/logs and reports a fixed
/// `gate_passed` — `false` simulates a job that was submitted without
/// `requires_approval` (or a gate never approved).
struct StubJob {
    gate: bool,
    checkpoints: Mutex<Vec<String>>,
}

impl StubJob {
    fn unapproved() -> Self {
        Self {
            gate: false,
            checkpoints: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl JobRun for StubJob {
    async fn checkpoint(&self, step: &str) -> Result<(), CapabilityError> {
        self.checkpoints.lock().unwrap().push(step.to_string());
        Ok(())
    }

    async fn log(&self, _line: &str) -> Result<(), CapabilityError> {
        Ok(())
    }

    async fn step(&self, _name: &str, _status: StepStatus) -> Result<(), CapabilityError> {
        Ok(())
    }

    fn gate_passed(&self) -> bool {
        self.gate
    }
}

/// Write an executable named `name` under `dir` (the managed-bin probe
/// only checks `is_executable`).
fn lay_down_exe(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, b"#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A PATH-style search list pointing at one absent dir: deterministic
/// "nothing installed" regardless of what the host happens to carry.
fn empty_search_path(dir: &Path) -> std::ffi::OsString {
    dir.join("nothing").into_os_string()
}

/// Write a tar.gz node-dist fixture whose layout mirrors the real
/// `node-v<ver>-<target>/` archive (`bin/node`, `bin/npm`, `lib/`).
fn fixture_tarball(dir: &Path) -> (std::path::PathBuf, Vec<u8>) {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    let path = dir.join("node-dist-fixture.tar.gz");
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    {
        let mut tar = tar::Builder::new(&mut encoder);
        let root = format!("node-v{}-linux-x64", node_dist::NODE_VERSION);
        let mut append = |name: &str, bytes: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(
                &mut header,
                format!("{root}/{name}"),
                std::io::Cursor::new(bytes.to_vec()),
            )
            .unwrap();
        };
        append("bin/node", b"#!/bin/sh\necho node\n");
        append("bin/npm", b"#!/bin/sh\necho npm\n");
        append("lib/node_modules/npm/package.json", b"{}\n");
        tar.finish().unwrap();
    }
    encoder.flush().unwrap();
    let bytes = encoder.finish().unwrap();
    std::fs::write(&path, &bytes).unwrap();
    (path, bytes)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn cli_status_reports_absent_when_clean() {
    let h = harness().await;
    let data = tempdir().unwrap();
    let cap = CliStatusCapability::new(data.path().to_path_buf())
        .with_search_path(empty_search_path(data.path()));

    let out = cap.call(&h.ctx, json!({})).await.unwrap();
    assert_eq!(out["node"], json!(false));
    for cli in ["claude", "devin", "aider", "codex", "gemini"] {
        assert_eq!(out["clis"][cli], json!(false), "{cli} reported present");
    }
}

#[tokio::test]
async fn cli_status_reports_managed_install() {
    let h = harness().await;
    let data = tempdir().unwrap();
    // Lay down the managed layout: <runtime>/node/bin/node +
    // <runtime>/cli/bin/claude — status must see them with no PATH help.
    let node_bin = data.path().join("runtime/node/bin");
    let cli_bin = data.path().join("runtime/cli/bin");
    std::fs::create_dir_all(&node_bin).unwrap();
    std::fs::create_dir_all(&cli_bin).unwrap();
    for (dir, name) in [(&node_bin, "node"), (&cli_bin, "claude")] {
        let p = dir.join(name);
        std::fs::write(&p, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    let cap = CliStatusCapability::new(data.path().to_path_buf())
        .with_search_path(empty_search_path(data.path()));
    let out = cap.call(&h.ctx, json!({})).await.unwrap();
    assert_eq!(out["node"], json!(true));
    assert_eq!(out["clis"]["claude"], json!(true));
    assert_eq!(out["clis"]["aider"], json!(false));
}

#[tokio::test]
async fn cli_caps_are_registered() {
    // The registry the server builds must carry both new capabilities —
    // a typo'd name is a silent 404 over /api/cap.
    let caps = remotease_platform_caps::capabilities();
    let names: Vec<&str> = caps.iter().map(|c| c.name()).collect();
    assert!(names.contains(&"cli.status"), "cli.status not registered");
    assert!(
        names.contains(&"cli.bootstrap"),
        "cli.bootstrap not registered"
    );
}

#[tokio::test]
async fn cli_bootstrap_rejects_unknown_cli() {
    let h = harness().await;
    let data = tempdir().unwrap();
    let cap = CliBootstrapCapability::new(data.path().to_path_buf());
    let err = cap
        .call(&h.ctx, json!({ "cli": "nonsense" }))
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)));
    // Aider is pip-installed and Devin ships its own installer — neither
    // is npm-managed, so bootstrap refuses them explicitly.
    for cli in ["aider", "devin"] {
        let err = cap.call(&h.ctx, json!({ "cli": cli })).await.unwrap_err();
        assert!(
            matches!(err, CapabilityError::InvalidInput(_)),
            "bootstrap accepted non-npm cli {cli}"
        );
    }
}

#[test]
fn bootstrap_plan_pins_node_version() {
    // The plan's contract: plan() hands the downloader an official
    // nodejs.org dist URL + SHA256 pinned to NODE_VERSION for the host
    // triple — nothing floating.
    let spec = node_dist::plan().expect("host triple has no node dist plan");
    assert_eq!(spec.version, node_dist::NODE_VERSION);
    assert!(spec.url.starts_with("https://nodejs.org/dist/v"));
    assert!(spec.url.contains(node_dist::NODE_VERSION));
    assert_eq!(spec.sha256.len(), 64);
    assert!(spec.sha256.chars().all(|c| c.is_ascii_hexdigit()));

    for target in ["linux-x64", "macos-arm64", "windows-x64"] {
        let spec =
            node_dist::plan_for(target).unwrap_or_else(|| panic!("no dist plan for {target}"));
        assert_eq!(spec.version, node_dist::NODE_VERSION);
        assert!(spec.url.contains(node_dist::NODE_VERSION));
        assert_eq!(spec.sha256.len(), 64);
        assert!(spec.sha256.chars().all(|c| c.is_ascii_hexdigit()));
    }
}

#[test]
fn install_rejects_checksum_mismatch() {
    let data = tempdir().unwrap();
    let (archive, _bytes) = fixture_tarball(data.path());
    let mut spec = node_dist::plan_for("linux-x64").unwrap();
    spec.sha256 = "0".repeat(64).leak();

    let runtime = data.path().join("runtime");
    let err =
        remotease_platform_caps::cli_bootstrap::install_node_archive(&spec, &archive, &runtime)
            .unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("sha256") || msg.contains("checksum"),
        "unexpected error: {msg}"
    );
    // Nothing half-installed: the managed node dir must not exist.
    assert!(!runtime.join("node").exists());
}

#[test]
fn install_extracts_verified_node() {
    let data = tempdir().unwrap();
    let (archive, bytes) = fixture_tarball(data.path());
    let sha = sha256_hex(&bytes).leak();
    let spec = node_dist::NodeDist {
        version: node_dist::NODE_VERSION,
        target: "linux-x64",
        url: "https://nodejs.org/dist/fixture.tar.gz",
        sha256: sha,
        archive: node_dist::ArchiveKind::TarGz,
    };
    let runtime = data.path().join("runtime");
    let node_dir =
        remotease_platform_caps::cli_bootstrap::install_node_archive(&spec, &archive, &runtime)
            .unwrap();
    assert_eq!(node_dir, runtime.join("node"));
    assert!(node_dir.join("bin/node").is_file());
    assert!(node_dir.join("bin/npm").is_file());
    // The archive's top-level dir is flattened away — the prelude points
    // at <runtime>/node/bin, not node-v<ver>-<target>/bin.
    assert!(
        !runtime
            .join(format!("node-v{}-linux-x64", node_dist::NODE_VERSION))
            .exists()
    );
}

#[tokio::test]
async fn cli_bootstrap_requires_approval_on_first_use() {
    // Managed prefix empty → a genuinely new install must gate. A `claude`
    // on PATH does not count: the job only short-circuits on the managed
    // `cli/bin` binary, so approval is decided by managed presence alone.
    let jobs = Arc::new(CapturingJobs::default());
    let h = harness_with_jobs(jobs.clone()).await;
    let data = tempdir().unwrap();
    let cap = CliBootstrapCapability::new(data.path().to_path_buf());

    cap.call(&h.ctx, json!({ "cli": "claude" })).await.unwrap();
    let submissions = jobs.submissions.lock().unwrap();
    let (_handler, meta) = submissions.last().unwrap();
    assert!(
        meta.requires_approval,
        "first-use install must submit requires_approval"
    );
}

#[tokio::test]
async fn cli_bootstrap_skips_approval_when_managed_cli_present() {
    // Already installed under `<runtime>/cli/bin` → re-run is a verify-only
    // pass and needs no approval.
    let jobs = Arc::new(CapturingJobs::default());
    let h = harness_with_jobs(jobs.clone()).await;
    let data = tempdir().unwrap();
    lay_down_exe(&data.path().join("runtime/cli/bin"), "claude");
    let cap = CliBootstrapCapability::new(data.path().to_path_buf());

    cap.call(&h.ctx, json!({ "cli": "claude" })).await.unwrap();
    let submissions = jobs.submissions.lock().unwrap();
    let (_handler, meta) = submissions.last().unwrap();
    assert!(
        !meta.requires_approval,
        "managed install present → verify-only, no approval"
    );
}

#[tokio::test]
async fn bootstrap_job_refuses_install_without_approval_gate() {
    // Defense in depth for the approval rule: whatever meta the job was
    // submitted with, the managed install may only run after a human passed
    // the gated `install` checkpoint — a job whose gate was never passed
    // must fail before any download or npm write.
    let jobs = Arc::new(CapturingJobs::default());
    let h = harness_with_jobs(jobs.clone()).await;
    let data = tempdir().unwrap();
    let cap = CliBootstrapCapability::new(data.path().to_path_buf());
    cap.call(&h.ctx, json!({ "cli": "claude" })).await.unwrap();
    let (handler, _meta) = {
        let submissions = jobs.submissions.lock().unwrap();
        submissions.last().unwrap().clone()
    };

    let job = StubJob::unapproved();
    let err = handler.run(&h.ctx, &job).await.unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("approval"),
        "unapproved job must refuse the install path, got: {msg}"
    );
    // No partial install: nothing may have been written into the runtime.
    assert!(!data.path().join("runtime/node").exists());
}

#[tokio::test]
async fn bootstrap_job_verify_only_when_managed_cli_present() {
    let jobs = Arc::new(CapturingJobs::default());
    let h = harness_with_jobs(jobs.clone()).await;
    let data = tempdir().unwrap();
    // `<runtime>/cli/bin/claude` exists → run() short-circuits before the
    // download, even on an unapproved stub job.
    lay_down_exe(&data.path().join("runtime/cli/bin"), "claude");
    let cap = CliBootstrapCapability::new(data.path().to_path_buf());
    cap.call(&h.ctx, json!({ "cli": "claude" })).await.unwrap();
    let (handler, _meta) = {
        let submissions = jobs.submissions.lock().unwrap();
        submissions.last().unwrap().clone()
    };

    let job = StubJob::unapproved();
    let out = handler.run(&h.ctx, &job).await.unwrap();
    assert_eq!(out["installed"], json!(true));
    assert!(!data.path().join("runtime/node").exists());
}

/// Serve `body` over a one-shot loopback HTTP listener — exercises the real
/// download path (streaming write → sha256 verify → extract) with no egress.
async fn serve_once(body: Vec<u8>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 4096];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                return;
            }
            req.extend_from_slice(&buf[..n]);
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(&body).await.unwrap();
    });
    format!("http://{addr}/node.tar.gz")
}

#[tokio::test]
async fn download_node_installs_from_http_and_cleans_part() {
    let data = tempdir().unwrap();
    let (_archive, bytes) = fixture_tarball(data.path());
    let url = serve_once(bytes.clone()).await;
    let sha = sha256_hex(&bytes).leak();
    let spec = node_dist::NodeDist {
        version: node_dist::NODE_VERSION,
        target: "linux-x64",
        url: url.leak(),
        sha256: sha,
        archive: node_dist::ArchiveKind::TarGz,
    };
    let runtime = data.path().join("runtime");
    let node_dir = remotease_platform_caps::cli_bootstrap::download_node(&spec, &runtime)
        .await
        .unwrap();
    assert!(node_dir.join("bin/node").is_file());
    // The in-flight `.part` file is always removed — success or failure.
    let leftovers: Vec<String> = std::fs::read_dir(&runtime)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".part"))
        .collect();
    assert!(leftovers.is_empty(), "leftover part files: {leftovers:?}");
}

/// The real download is env-gated so CI and dev machines never fetch:
/// `REMOTEASE_E2E_NET=1 cargo test -p remotease-platform-caps -- --include-ignored`.
#[tokio::test]
#[ignore]
async fn e2e_downloads_real_node() {
    if std::env::var("REMOTEASE_E2E_NET").ok().as_deref() != Some("1") {
        return;
    }
    let data = tempdir().unwrap();
    let spec = node_dist::plan().unwrap();
    remotease_platform_caps::cli_bootstrap::download_node(&spec, &data.path().join("runtime"))
        .await
        .unwrap();
    assert!(data.path().join("runtime/node/bin").is_dir());
}

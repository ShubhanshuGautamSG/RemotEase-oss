//! M4 Task 9 e2e — the `dev` app's golden path driven through the
//! capability spine the way `remotease serve` wires it: real inventory,
//! secrets store, and durable job runner on one registry, real
//! `ssh.exec` against a real sshd, the `dev.*` caps registered natively.
//!
//!   vps.import (root password) → secrets.new_key → ssh.exec installs
//!   the pubkey → set_credentials (key auth) → dev.setup job →
//!   `installed` row → dev.status running → dev.open returns the
//!   scripted forward's loopback URL → dev.remote_ssh → dev.close kills
//!   the child → dev.uninstall parks at `uninstall` → approve → remote
//!   files gone, row removed.
//!
//! The "VPS" is the M1 docker container (`scripts/fake-vps.Dockerfile`,
//! stock OpenSSH) when a docker daemon is up, else the scripted
//! in-process russh server — the same fallback the Task-13 e2e uses.
//! The container has no systemd (`/run/systemd/system` never exists), so
//! the install script exercises its `nohup`+pidfile fallback; the
//! systemd path stays unit-test territory.
//!
//! No real tunnel ever opens: `ssh.forward` runs through a scripted
//! `ForwardSpawner` injected via `register_with_spawner`, so the test
//! records the exact spec argv instead of forking `ssh`.
//!
//! The code-server tarball is the committed fixture
//! `tests/fixtures/fake-code-server.tar.gz`, never a real download or a
//! host-`tar` artifact: a stub `bin/code-server` under
//! `code-server-4.138.0-fake-linux-amd64` that sleeps holding its argv
//! so `pgrep` matches. It is docker-cp'd onto the box under a
//! `code-server-*` name, so `dev.setup`'s `release_url` override is
//! `file:///root/…` — the box's own curl reads a local path. `file:` is
//! `check_release_url`'s test-rig escape hatch, gated behind
//! `REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL=1` (set below) — chosen over an
//! http stub because it needs no server and no container→host
//! networking (documented in core.rs).

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use remotease_inventory::Inventory;
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_platform_caps::{ForwardChild, ForwardSpawner, ForwardSpec};
use remotease_registry::{Actor, CapabilityError, Registry};
use remotease_secrets::SecretStore;
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::io::AsyncReadExt;

const ROOT_PASSWORD: &str = "e2e-root-password";
const VPS_NAME: &str = "e2e-dev-box";
const IMAGE: &str = "remotease-e2e-fake-vps";
/// The fixture's in-tarball top dir and file name — the
/// `code-server-<v>-linux-<a>` shape so `release_version` records
/// `4.138.0-fake` as what was installed.
const FIXTURE_TOP: &str = "code-server-4.138.0-fake-linux-amd64";
const FIXTURE_TAR: &str = "fake-code-server.tar.gz";
/// Where `docker cp` stages the fixture on the box — the `file://` URL
/// `release_url` points at. Kept `code-server-*`-shaped so
/// `release_version` still records `4.138.0-fake`.
const BOX_TARBALL: &str = "/root/code-server-4.138.0-fake-linux-amd64.tar.gz";
const REMOTE_PORT: u16 = 8080;

// ── scripted ForwardSpawner (same fake the Task-2 cap tests use) ────

struct FakeSpawner {
    specs: Mutex<Vec<ForwardSpec>>,
    children: Mutex<Vec<Arc<ChildState>>>,
}

struct ChildState {
    alive: AtomicBool,
    killed: AtomicBool,
}

struct FakeChild(Arc<ChildState>);

impl ForwardChild for FakeChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.0.alive.load(Ordering::SeqCst) {
            Ok(None)
        } else {
            Ok(Some(exit_ok()))
        }
    }

    fn kill(&mut self) -> io::Result<()> {
        self.0.killed.store(true, Ordering::SeqCst);
        self.0.alive.store(false, Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(unix)]
fn exit_ok() -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    ExitStatus::from_raw(0)
}

#[cfg(windows)]
fn exit_ok() -> ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    ExitStatus::from_raw(0)
}

impl ForwardSpawner for FakeSpawner {
    fn spawn(&self, spec: &ForwardSpec) -> io::Result<Box<dyn ForwardChild>> {
        self.specs.lock().unwrap().push(spec.clone());
        let state = Arc::new(ChildState {
            alive: AtomicBool::new(true),
            killed: AtomicBool::new(false),
        });
        self.children.lock().unwrap().push(state.clone());
        Ok(Box::new(FakeChild(state)))
    }

    fn wait_ready<'a>(
        &'a self,
        _spec: &'a ForwardSpec,
        child: &'a mut dyn ForwardChild,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            match child.try_wait() {
                Ok(None) => Ok(()),
                Ok(Some(status)) => Err(io::Error::other(format!(
                    "forward exited during startup ({status})"
                ))),
                Err(e) => Err(e),
            }
        })
    }
}

impl FakeSpawner {
    fn spawned_specs(&self) -> Vec<ForwardSpec> {
        self.specs.lock().unwrap().clone()
    }

    fn child(&self, i: usize) -> Arc<ChildState> {
        self.children.lock().unwrap()[i].clone()
    }
}

// ── the rig: `serve`-equivalent wiring with the spawner seam ────────

struct Rig {
    dir: TempDir,
    home: TempDir,
    jobs: Jobs,
    registry: Registry,
    spawner: Arc<FakeSpawner>,
}

async fn rig() -> Rig {
    let dir = tempdir().unwrap();
    let home = tempdir().unwrap();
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
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        dir.path().join("job-logs"),
    );
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());

    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
    });
    // Platform primitives exactly as open_platform registers them —
    // except forwards spawn through the scripted fake.
    remotease_platform_caps::register_with_spawner(
        &registry,
        Some(home.path().to_path_buf()),
        spawner.clone(),
    );
    // `vps.*` for import + profile.write, `dev.*` under test — the same
    // native registration `open_platform` performs.
    remotease_app_vps::register(&registry);
    remotease_app_dev::register(&registry);

    Rig {
        dir,
        home,
        jobs,
        registry,
        spawner,
    }
}

async fn invoke(rig: &Rig, name: &str, input: Value) -> Result<Value, CapabilityError> {
    rig.registry.invoke(Actor::Human, name, input).await
}

async fn wait_for(jobs: &Jobs, id: JobId, pred: impl Fn(&JobState) -> bool) -> JobState {
    let mut last = JobState::Queued;
    for _ in 0..600 {
        let rec = jobs.get(id).await.unwrap();
        last = rec.state.clone();
        if pred(&rec.state) {
            return rec.state;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("job {} did not reach expected state; last {last:?}", id.0);
}

// ── the SSH target: docker sshd, else the scripted in-process server ─

enum Target {
    Docker { container: String },
    InProcess(Box<TestServer>),
}

impl Target {
    async fn start() -> Self {
        if let Some(container) = docker_fake_vps().await {
            return Self::Docker { container };
        }
        Self::InProcess(Box::new(
            TestServer::start_scripted(ROOT_PASSWORD, true, scripted_shell()).await,
        ))
    }

    async fn port(&self) -> u16 {
        match self {
            Self::Docker { container } => docker_port(container).await,
            Self::InProcess(server) => server.addr.port(),
        }
    }

    /// Ship the fixture tarball onto the box so the install script's
    /// `file://` fetch reads a local path. In-process execs are scripted
    /// — nothing to copy, the URL is never actually dereferenced.
    async fn stage_fixture(&self, tarball: &Path) {
        let Self::Docker { container } = self else {
            return;
        };
        let status = tokio::process::Command::new("docker")
            .args(["cp"])
            .arg(tarball)
            .arg(format!("{container}:{BOX_TARBALL}"))
            .status()
            .await
            .expect("docker cp");
        assert!(status.success(), "docker cp fixture failed");
    }

    /// The install tree still exists on the box — the pre-approval
    /// assertion that `dev.uninstall` has removed nothing yet. Both
    /// targets run the same remote `test -d` filesystem check; the
    /// in-process server answers it from which generated scripts its
    /// scripted shell has seen run.
    async fn install_intact(&self, rig: &Rig, vps_id: i64) -> bool {
        invoke(
            rig,
            "ssh.exec",
            json!({
                "vps_id": vps_id,
                "cmd": format!("test -d \"$HOME/.local/lib/{FIXTURE_TOP}\""),
            }),
        )
        .await
        .unwrap()["exit_code"]
            == json!(0)
    }

    /// Everything the install created is gone — the post-approval
    /// assertion, checked the same way on both targets.
    async fn install_gone(&self, rig: &Rig, vps_id: i64) -> bool {
        invoke(
            rig,
            "ssh.exec",
            json!({
                "vps_id": vps_id,
                "cmd": format!(
                    "test ! -d \"$HOME/.local/lib/{FIXTURE_TOP}\" \
                     && test ! -f \"$HOME/.local/share/remotease-dev/code-server.pid\" \
                     && test ! -L \"$HOME/.local/bin/code-server\""
                ),
            }),
        )
        .await
        .unwrap()["exit_code"]
            == json!(0)
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        if let Self::Docker { container } = self {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let container = container.clone();
                handle.spawn(async move {
                    let _ = tokio::process::Command::new("docker")
                        .args(["rm", "-f", &container])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .await;
                });
            } else {
                let _ = Command::new("docker")
                    .args(["rm", "-f", container])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }
    }
}

async fn docker_ok() -> bool {
    tokio::process::Command::new("docker")
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
}

async fn docker_build() -> bool {
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("scripts");
    tokio::process::Command::new("docker")
        .arg("build")
        .arg("-t")
        .arg(IMAGE)
        .arg("-f")
        .arg(scripts.join("fake-vps.Dockerfile"))
        .arg(&scripts)
        .status()
        .await
        .is_ok_and(|s| s.success())
}

async fn docker_fake_vps() -> Option<String> {
    if !docker_ok().await {
        return None;
    }
    let built = tokio::process::Command::new("docker")
        .args(["image", "inspect", IMAGE])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
        || docker_build().await;
    if !built {
        eprintln!("dev_e2e: docker image build failed — in-process server");
        return None;
    }

    let out = tokio::process::Command::new("docker")
        .args([
            "run",
            "-d",
            "--rm",
            "-e",
            &format!("ROOT_PASSWORD={ROOT_PASSWORD}"),
            "-p",
            "127.0.0.1::22",
            IMAGE,
        ])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let container = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let port = docker_port(&container).await;

    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let ready = async {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .ok()?;
            let mut buf = [0u8; 32];
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
                .await
                .ok()?
                .ok()?;
            (n >= 4 && &buf[..4] == b"SSH-").then_some(())
        }
        .await;
        if ready.is_some() {
            return Some(container);
        }
        if Instant::now() >= deadline {
            let _ = tokio::process::Command::new("docker")
                .args(["rm", "-f", &container])
                .status()
                .await;
            eprintln!("dev_e2e: container never started sshd — in-process server");
            return None;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn docker_port(container: &str) -> u16 {
    let out = tokio::process::Command::new("docker")
        .args(["port", container, "22/tcp"])
        .output()
        .await
        .expect("docker port");
    let text = String::from_utf8_lossy(&out.stdout);
    text.rsplit(':')
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("cannot parse docker port: {text:?}"))
}

/// The `release_url` the test drives `dev.setup` with — shared by the
/// invoke below and the scripted shell's install-command matcher, so
/// the two can never drift apart.
fn release_url() -> String {
    format!("file://{BOX_TARBALL}")
}

/// Scripted shell for the in-process fallback. Install state is
/// modelled on which generated scripts the box has *actually* run: a
/// command counts as the install (resp. uninstall) only when it equals
/// the real `script_cmd` output for `install_script` (resp.
/// `uninstall_script`) — not merely anything piped to `bash -s`. The
/// `test -d`/`pgrep` branches then answer the same filesystem/process
/// checks the docker path issues.
fn scripted_shell() -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    let install_cmd = remotease_app_dev::core::script_cmd(
        &remotease_app_dev::core::install_script(&release_url(), REMOTE_PORT)
            .expect("file:// release_url is gated on by the test rig"),
    );
    let uninstall_cmd = remotease_app_dev::core::script_cmd(
        &remotease_app_dev::core::uninstall_script(REMOTE_PORT),
    );
    move |cmd: &str, prior: &[String]| {
        let installs = prior.iter().filter(|c| **c == install_cmd).count();
        let uninstalls = prior.iter().filter(|c| **c == uninstall_cmd).count();
        let installed = installs > uninstalls;
        if cmd == "uname -sm" {
            (0, "Linux x86_64\n".to_string(), String::new())
        } else if cmd == "uname -m" {
            (0, "x86_64\n".to_string(), String::new())
        } else if cmd == "true" || cmd.contains("base64 -d | bash -s") {
            (0, String::new(), String::new())
        } else if cmd.starts_with("pgrep ") {
            // verify_cmd: pgrep's pid list on stdout; the healthz curl
            // sets the exit code (the stub serves nothing → 1 either way).
            if installed {
                (1, "4242\n".to_string(), String::new())
            } else {
                (1, String::new(), String::new())
            }
        } else if cmd.starts_with("test ! -d") {
            if installed {
                (1, String::new(), String::new())
            } else {
                (0, String::new(), String::new())
            }
        } else if cmd.starts_with("test -d") {
            if installed {
                (0, String::new(), String::new())
            } else {
                (1, String::new(), String::new())
            }
        } else {
            // authorized_keys append and anything else: succeed.
            (0, String::new(), String::new())
        }
    }
}

// ── the fixture tarball ────────────��────────────────────────────────

/// The committed `tests/fixtures/fake-code-server.tar.gz` — the plan's
/// named fixture path, so the e2e never needs host `tar`. Contents: a
/// `bin/code-server` stub under `code-server-4.138.0-fake-linux-amd64`
/// that sleeps holding its argv (no `exec` — the shell's own cmdline is
/// what `pgrep -f 'code-server.*:8080'` matches).
fn fixture_tarball() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(FIXTURE_TAR)
}

/// The root password must appear nowhere under the data dir — secrets
/// store, WAL, and job logs hold ciphertext or hashes only.
fn assert_value_absent(dir: &Path, needle: &str) {
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        for entry in std::fs::read_dir(&p).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                    "raw secret found at rest in {}",
                    path.display()
                );
            }
        }
    }
}

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dev_golden_path_setup_open_uninstall() {
    // The file:// release_url override is `check_release_url`'s gated
    // test-rig escape hatch — this rig opts in.
    // SAFETY: only ever set to "1" here, never mutated again; readers
    // observe either unset or the intended value.
    unsafe {
        std::env::set_var("REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL", "1");
    }
    let target = Target::start().await;
    let rig = rig().await;
    let tarball = fixture_tarball();
    target.stage_fixture(&tarball).await;
    let ssh_port = target.port().await;

    // ── import the box on its root password ──
    let out = invoke(
        &rig,
        "vps.import",
        json!({
            "ip": "127.0.0.1",
            "ssh_port": ssh_port,
            "root_password": ROOT_PASSWORD,
            "name": VPS_NAME,
        }),
    )
    .await
    .unwrap();
    assert_eq!(out["vps"]["status"], "reachable", "{out}");
    let vps_id = out["vps"]["id"].as_i64().expect("vps id");
    let password_ref = out["vps"]["password_ref"]
        .as_str()
        .expect("import stored a password ref")
        .to_string();

    // ── give the box a deploy key (ssh.forward requires key_ref) ──
    let out = invoke(&rig, "secrets.new_key", json!({ "label": "e2e-dev" }))
        .await
        .unwrap();
    let key_ref = out["ref"].as_str().expect("key ref").to_string();
    let public_key = out["public_key"].as_str().expect("public key");
    let out = invoke(
        &rig,
        "ssh.exec",
        json!({
            "vps_id": vps_id,
            "cmd": format!(
                "mkdir -p \"$HOME/.ssh\" && printf '%s\\n' '{public_key}' >> \"$HOME/.ssh/authorized_keys\""
            ),
        }),
    )
    .await
    .unwrap();
    assert_eq!(out["exit_code"], json!(0), "pubkey install: {out}");
    invoke(
        &rig,
        "inventory.vps.set_credentials",
        json!({
            "id": vps_id,
            "ssh_user": "root",
            "key_ref": key_ref,
            "password_ref": password_ref,
        }),
    )
    .await
    .unwrap();

    // ── dev.setup: install job (not gated) over the fixture tarball ──
    let out = invoke(
        &rig,
        "dev.setup",
        json!({
            "vps_id": vps_id,
            "workspace": "/root/work",
            "release_url": release_url(),
        }),
    )
    .await
    .unwrap();
    let setup_job = JobId(out["job_id"].as_i64().expect("job_id"));
    let state = wait_for(&rig.jobs, setup_job, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // ── installed row ──
    let out = invoke(&rig, "inventory.dev.get", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    let install = &out["install"];
    assert_eq!(install["status"], json!("installed"), "{install}");
    assert_eq!(install["flavor"], json!("code-server"));
    assert_eq!(install["version"], json!("4.138.0-fake"), "{install}");
    assert_eq!(install["remote_port"], json!(REMOTE_PORT));
    assert_eq!(install["workspace"], json!("/root/work"));

    // ── dev.status: the stub process answers pgrep; nothing forwards yet ──
    let out = invoke(&rig, "dev.status", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["running"], json!(true), "{out}");
    assert_eq!(out["forward"], Value::Null);

    // ── dev.open: scripted spawner records the forward spec ──
    let out = invoke(&rig, "dev.open", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    let local_port = out["local_port"].as_u64().expect("local_port") as u16;
    assert_eq!(
        out["url"],
        json!(format!(
            "http://127.0.0.1:{local_port}/?folder=%2Froot%2Fwork"
        )),
        "{out}"
    );
    let specs = rig.spawner.spawned_specs();
    assert_eq!(specs.len(), 1, "one forward spawned");
    let spec = &specs[0];
    assert_eq!(spec.vps_id, vps_id);
    assert_eq!(spec.user, "root");
    assert_eq!(spec.host, "127.0.0.1");
    assert_eq!(spec.port, ssh_port);
    assert_eq!(spec.remote_port, REMOTE_PORT);
    assert_eq!(spec.local_port, local_port);
    // The keyfile materialized under the managed dir, owner-only.
    assert!(
        spec.keyfile
            .starts_with(rig.home.path().join(".remotease/keys")),
        "keyfile {} outside managed dir",
        spec.keyfile.display()
    );
    #[cfg(unix)]
    assert_eq!(file_mode(&spec.keyfile), 0o600);

    // ── dev.status now reports the live forward ──
    let out = invoke(&rig, "dev.status", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["forward"]["local_port"], json!(local_port), "{out}");

    // ── dev.remote_ssh: profile write + vscode:// deep link ──
    let out = invoke(&rig, "dev.remote_ssh", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["alias"], json!("remotease-e2e-dev-box"), "{out}");
    assert_eq!(
        out["url"],
        json!("vscode://vscode-remote/ssh-remote+remotease-e2e-dev-box/root/work"),
        "{out}"
    );

    // ── dev.close: the forward child is killed ──
    let out = invoke(&rig, "dev.close", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["stopped"], json!(1));
    assert!(rig.spawner.child(0).killed.load(Ordering::SeqCst));

    // ── dev.uninstall: parks at the `uninstall` gate, remote intact ──
    let out = invoke(&rig, "dev.uninstall", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    let uninstall_job = JobId(out["job_id"].as_i64().expect("job_id"));
    let state = wait_for(&rig.jobs, uninstall_job, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "uninstall".to_string()
        },
        "teardown parks at the uninstall gate"
    );
    assert!(
        target.install_intact(&rig, vps_id).await,
        "no remote removal may run before approval"
    );

    rig.jobs.approve(uninstall_job).await.unwrap();
    let state = wait_for(&rig.jobs, uninstall_job, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // ── row gone, remote files gone, code-server no longer running ──
    let out = invoke(&rig, "inventory.dev.get", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["install"], Value::Null, "{out}");
    assert!(
        target.install_gone(&rig, vps_id).await,
        "install tree, pidfile, and symlink must be removed"
    );
    let out = invoke(
        &rig,
        "ssh.exec",
        json!({
            "vps_id": vps_id,
            "cmd": remotease_app_dev::core::verify_cmd(REMOTE_PORT),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        out["stdout"].as_str().unwrap_or_default().trim(),
        "",
        "pgrep must find no code-server after uninstall: {out}"
    );

    // The imported root password never landed on disk.
    assert_value_absent(rig.dir.path(), ROOT_PASSWORD);
}

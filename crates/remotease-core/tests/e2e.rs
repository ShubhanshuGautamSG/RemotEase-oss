//! Task 13 e2e — the M1 golden path driven against the real `remotease`
//! binary over its real HTTP API:
//!
//!   import (password auth) → `vps.harden` dry-run → real run → job parks
//!   at the `lockout` approval gate → approve → hardened → `vps.profile.write`
//!
//! The "VPS" is a real SSH server, not a stubbed transport: a Docker
//! container built from `scripts/fake-vps.Dockerfile` (stock OpenSSH; only
//! `systemctl`/`ufw` are marker-file shims since a container has neither
//! systemd nor netfilter) when docker is available, otherwise the scripted
//! in-process russh server from `remotease-ssh` emulating the same
//! hardening state transitions.
//!
//! Ordering asserts (spec §8 lockout rule): before approval the box has no
//! lockout artifacts — `/etc/ssh/sshd_config.d/99-remotease.conf` absent on
//! docker, no `sshd_config.d` exec on the in-process server — and the job
//! log records `new login verified` strictly before `lockout: ok`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use remotease_ssh::testserver::TestServer;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::io::AsyncReadExt;

const ROOT_PASSWORD: &str = "e2e-root-password";
const VPS_NAME: &str = "e2e-box";
const IMAGE: &str = "remotease-e2e-fake-vps";
const SESSION_TOKEN: &str = "e2e-session-token-32chars-padding!!!";

/// A `remotease serve` process: real config, real stores, real HTTP bind —
/// with HOME pointed at a tempdir so `vps.profile.write` lands somewhere
/// hermetic. `kill_on_drop` tears the child down with the struct.
struct Serve {
    child: tokio::process::Child,
    base: String,
    data_dir: TempDir,
    home: TempDir,
}

impl Serve {
    /// Spawn `remotease serve` and wait for `/api/health`. Claiming a port
    /// and then letting the binary rebind it leaves a window where another
    /// parallel test can take the same port, so a child that exits before
    /// answering is retried on a freshly claimed port.
    async fn start() -> Self {
        let mut last_error = String::new();
        for _ in 0..5 {
            let mut serve = Self::spawn().await;
            match serve.wait_healthy().await {
                Ok(()) => return serve,
                Err(reason) => last_error = reason,
            }
        }
        panic!("remotease serve never became healthy: {last_error}");
    }

    async fn spawn() -> Self {
        let data_dir = tempdir().unwrap();
        let home = tempdir().unwrap();
        // Claim a free port, then let the binary rebind it.
        let bind = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            drop(listener);
            addr
        };
        tokio::fs::write(
            data_dir.path().join("config.json"),
            serde_json::to_string_pretty(&json!({
                "bind": bind.to_string(),
                "session_token": SESSION_TOKEN,
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_remotease"))
            .arg("--data-dir")
            .arg(data_dir.path())
            .arg("serve")
            .env("HOME", home.path())
            // `dirs::home_dir` reads no env on Windows — the managed-file
            // root moves via the explicit override so the profile write
            // lands under the temp home on every OS.
            .env("REMOTEASE_HOME", home.path())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn remotease serve");

        Self {
            child,
            base: format!("http://{bind}"),
            data_dir,
            home,
        }
    }

    /// `Ok` once `/api/health` answers 2xx; `Err` when the child exits
    /// first (e.g. its bind raced another test's port claim) or the
    /// deadline passes.
    async fn wait_healthy(&mut self) -> Result<(), String> {
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return Err(format!("serve exited early: {status}"));
            }
            match client.get(format!("{}/api/health", self.base)).send().await {
                Ok(resp) if resp.status().is_success() => return Ok(()),
                _ => {
                    if Instant::now() >= deadline {
                        return Err("no /api/health response within 30s".to_string());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    /// One job's log file (`job-logs/<id>.log` under the data dir).
    async fn job_log(&self, job_id: i64) -> String {
        let path = self
            .data_dir
            .path()
            .join("job-logs")
            .join(format!("{job_id}.log"));
        tokio::fs::read_to_string(&path)
            .await
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
    }
}

/// The SSH target standing in for a real VPS.
enum Target {
    /// Stock sshd in a container; lockout is observed via `docker exec`.
    Docker { container: String },
    /// Scripted russh server; lockout is observed in `executed_commands`.
    InProcess(Box<TestServer>),
}

impl Target {
    /// Start the containerized fake VPS, or the in-process server when
    /// docker cannot build/run the image here.
    async fn start() -> Self {
        if let Some(container) = docker_fake_vps().await {
            return Self::Docker { container };
        }
        Self::InProcess(Box::new(
            TestServer::start_scripted(ROOT_PASSWORD, true, scripted_shell()).await,
        ))
    }

    async fn ssh_port(&self) -> u16 {
        match self {
            Self::Docker { container } => docker_port(container).await,
            Self::InProcess(server) => server.addr.port(),
        }
    }

    /// True once `/etc/ssh/sshd_config.d/99-remotease.conf` (docker) or any
    /// `sshd_config.d` exec (in-process) exists on the box — i.e. the
    /// lockout step ran.
    async fn lockout_applied(&self) -> bool {
        match self {
            Self::Docker { container } => tokio::process::Command::new("docker")
                .args([
                    "exec",
                    container,
                    "test",
                    "-f",
                    "/etc/ssh/sshd_config.d/99-remotease.conf",
                ])
                .status()
                .await
                .is_ok_and(|s| s.success()),
            Self::InProcess(server) => server
                .executed_commands()
                .iter()
                .any(|c| c.contains("sshd_config.d")),
        }
    }

    /// True once any recipe mutator has run on the box (dry runs must not).
    async fn hardening_started(&self) -> bool {
        match self {
            Self::Docker { container } => tokio::process::Command::new("docker")
                .args(["exec", container, "id", "deploy"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .is_ok_and(|s| s.success()),
            Self::InProcess(server) => server
                .executed_commands()
                .iter()
                .any(|c| c.starts_with("useradd")),
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        if let Self::Docker { container } = self {
            // Detached `docker rm -f`: fire-and-forget so the drop never
            // blocks. Inside a runtime it rides a spawned task; after
            // shutdown only a detached std spawn is possible.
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

/// `docker run` the fake VPS and wait for sshd's banner on the published
/// loopback port. `None` when docker or the image build is unavailable.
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
        eprintln!("e2e: docker image build failed — using in-process server");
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

    // sshd is ready once it answers a connect with its `SSH-` banner.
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
            eprintln!("e2e: fake-vps container never started sshd — in-process server");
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
    // "22/tcp -> 127.0.0.1:PORT" — take the port after the last colon.
    text.rsplit(':')
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("cannot parse docker port: {text:?}"))
}

/// Scripted shell for the in-process fallback: check/verify probes report
/// "not applied" until the mutating command has run (same model as the
/// app-vps harden tests); every `run` succeeds.
fn scripted_shell() -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    |cmd: &str, prior: &[String]| {
        let ran = |pat: &str| prior.iter().any(|c| c.contains(pat));
        match cmd {
            "uname -sm" | "uname" => return (0, "Linux x86_64\n".to_string(), String::new()),
            "cat /etc/os-release" => {
                return (0, "ID=ubuntu\n".to_string(), String::new());
            }
            "ss -tln" => {
                return (0, "LISTEN 0 128 0.0.0.0:22\n".to_string(), String::new());
            }
            _ => {}
        }
        let applied = if cmd.starts_with("id ") {
            ran("useradd")
        } else if cmd.contains("grep -qF") || cmd.starts_with("test -s ") {
            ran(">> /home/")
        } else if cmd.contains("ufw --force enable") {
            true
        } else if cmd.starts_with("command -v ufw") || cmd.starts_with("ufw status") {
            ran("ufw --force enable")
        } else if cmd.starts_with("systemctl is-active") {
            ran("enable --now fail2ban")
        } else if cmd.starts_with("dpkg-query") {
            ran("apt-get install -y -qq unattended-upgrades")
        } else {
            // `true` (verify_probe) and every mutating run command.
            true
        };
        if applied {
            (0, String::new(), String::new())
        } else {
            (1, String::new(), format!("not applied: {cmd}\n"))
        }
    }
}

struct Api {
    client: reqwest::Client,
    base: String,
}

impl Api {
    fn new(base: &str) -> Self {
        Self {
            client: reqwest::Client::new(),
            base: base.to_string(),
        }
    }

    /// `POST /api/cap/{name}`; panics with the response body on non-2xx.
    async fn cap(&self, name: &str, input: Value) -> Value {
        let resp = self
            .client
            .post(format!("{}/api/cap/{name}", self.base))
            .bearer_auth(SESSION_TOKEN)
            .json(&json!({ "input": input }))
            .send()
            .await
            .unwrap_or_else(|e| panic!("cap {name} request failed: {e}"));
        let status = resp.status();
        let body: Value = resp.json().await.expect("cap response is json");
        assert!(status.is_success(), "cap {name} returned {status}: {body}");
        body
    }

    async fn job(&self, id: i64) -> Value {
        let resp = self
            .client
            .get(format!("{}/api/jobs/{id}", self.base))
            .bearer_auth(SESSION_TOKEN)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "job {id}: {}", resp.status());
        resp.json().await.unwrap()
    }

    async fn job_result(&self, id: i64) -> Value {
        let body: Value = self
            .client
            .get(format!("{}/api/jobs/{id}/result", self.base))
            .bearer_auth(SESSION_TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        body["result"].clone()
    }

    async fn approve(&self, id: i64) {
        let resp = self
            .client
            .post(format!("{}/api/jobs/{id}/approve", self.base))
            .bearer_auth(SESSION_TOKEN)
            .send()
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "approve job {id}: {} {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }

    /// Poll the job row until its state tag satisfies `want` (state names
    /// are the serde tag: `done`, `awaiting`, `failed`, …). Panics on
    /// `failed` unless that is what was asked for.
    async fn wait_job(&self, id: i64, want: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let job = self.job(id).await;
            let tag = job["state"]["state"].as_str().unwrap_or_default();
            if tag == want {
                return job;
            }
            if tag == "failed" && want != "failed" {
                panic!("job {id} failed: {}", job["state"]["error"]);
            }
            assert!(
                Instant::now() < deadline,
                "job {id} never reached {want}: {job}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn golden_path_import_harden_approve_profile() {
    let target = Target::start().await;
    let serve = Serve::start().await;
    let api = Api::new(&serve.base);

    // Auth gate: the API refuses unauthenticated capability calls.
    let resp = api
        .client
        .post(format!("{}/api/cap/vps.import", api.base))
        .json(&json!({ "input": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "/api/cap without a token must be 401");

    // ── import: bring the box under management with its root password ──
    let out = api
        .cap(
            "vps.import",
            json!({
                "ip": "127.0.0.1",
                "ssh_port": target.ssh_port().await,
                "root_password": ROOT_PASSWORD,
                "name": VPS_NAME,
            }),
        )
        .await;
    assert_eq!(
        out["vps"]["status"], "reachable",
        "import probe must succeed: {out}"
    );
    let vps_id = out["vps"]["id"]
        .as_i64()
        .expect("import returns the inventory id");
    let password_ref = out["vps"]["password_ref"].as_str().unwrap_or_default();
    assert!(
        password_ref.starts_with("password:"),
        "password must be an opaque ref: {out}"
    );
    assert!(
        !out.to_string().contains(ROOT_PASSWORD),
        "import response must never carry secret material"
    );

    // ── dry-run: renders the recipe, executes nothing ──
    let out = api
        .cap("vps.harden", json!({ "vps_id": vps_id, "dry_run": true }))
        .await;
    let dry_id = out["job_id"].as_i64().expect("dry-run job_id");
    api.wait_job(dry_id, "done").await;
    let result = api.job_result(dry_id).await;
    let steps = result["steps"].as_array().expect("rendered steps");
    let names: Vec<&str> = steps.iter().filter_map(|s| s["name"].as_str()).collect();
    let verify_at = names
        .iter()
        .position(|&n| n == "verify_new_login")
        .expect("recipe has verify_new_login");
    let lockout_at = names
        .iter()
        .position(|&n| n == "lockout")
        .expect("recipe has lockout");
    assert!(
        verify_at < lockout_at,
        "verify_new_login must precede lockout: {names:?}"
    );
    assert_eq!(steps[lockout_at]["destructive"], true);
    assert!(
        !target.hardening_started().await && !target.lockout_applied().await,
        "a dry run must not touch the box"
    );

    // ── real run: parks at the lockout approval gate ──
    let out = api.cap("vps.harden", json!({ "vps_id": vps_id })).await;
    let job_id = out["job_id"].as_i64().expect("job_id");
    let job = api.wait_job(job_id, "awaiting").await;
    assert_eq!(
        job["state"]["step"], "lockout",
        "the approval gate is the destructive lockout step: {job}"
    );

    // The gate holds: the verify probe already ran (its own connection, and
    // its log lines) but no lockout artifact exists on the box yet.
    assert!(
        !target.lockout_applied().await,
        "lockout must not run before approval"
    );
    if let Target::InProcess(server) = &target {
        assert!(
            server.executed_commands().iter().any(|c| c == "true"),
            "verify_probe's second-connection `true` must precede the gate: {:?}",
            server.executed_commands()
        );
    }
    let log = serve.job_log(job_id).await;
    assert!(
        log.contains("verifying second login") && log.contains("new login verified"),
        "job log must show the new login verified before the gate: {log}"
    );

    // ── approve: the job finishes and the box is locked out ──
    api.approve(job_id).await;
    let job = api.wait_job(job_id, "done").await;
    assert_eq!(
        job["actor"], "human",
        "HTTP-driven job runs as Human: {job}"
    );

    let result = api.job_result(job_id).await;
    assert_eq!(result["hardened"], true, "{result}");
    assert_eq!(result["user"], "deploy");
    assert!(
        result["key_ref"]
            .as_str()
            .unwrap_or_default()
            .starts_with("ssh_key:"),
        "the deploy key is an opaque ref: {result}"
    );
    let steps_run = result["steps_run"].as_array().expect("steps_run");
    let verify_run = steps_run
        .iter()
        .position(|s| s == "verify_new_login")
        .expect("verify ran");
    let lockout_run = steps_run
        .iter()
        .position(|s| s == "lockout")
        .expect("lockout ran");
    assert!(verify_run < lockout_run, "steps_run: {steps_run:?}");
    assert!(target.lockout_applied().await, "lockout ran after approval");

    let log = serve.job_log(job_id).await;
    let verified = log.find("new login verified").expect("verify logged");
    let locked = log.find("lockout: ok").expect("lockout logged");
    assert!(
        verified < locked,
        "verify must be logged before lockout: {log}"
    );

    // ── profile.write: the golden path's last step ──
    let out = api
        .cap("vps.profile.write", json!({ "vps_id": vps_id }))
        .await;
    let host = out["host"].as_str().expect("host alias");
    assert_eq!(host, "remotease-e2e-box");

    let conf_path = PathBuf::from(out["path"].as_str().expect("profile path"));
    let key_path = PathBuf::from(out["key_path"].as_str().expect("key path"));
    assert_eq!(
        conf_path,
        serve.home.path().join(".ssh").join("config.d").join(host),
        "profile lands under the spawned serve's HOME"
    );
    let conf = tokio::fs::read_to_string(&conf_path).await.unwrap();
    assert!(conf.contains(&format!("Host {host}")), "{conf}");
    assert!(conf.contains("User deploy"), "{conf}");
    assert!(
        conf.contains(&format!("Port {}", target.ssh_port().await)),
        "{conf}"
    );
    let key = tokio::fs::read_to_string(&key_path).await.unwrap();
    assert!(
        key.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"),
        "materialized key file: {}",
        &key[..32.min(key.len())]
    );
    assert_private_perms(&conf_path).await;
    assert_private_perms(&key_path).await;
}

#[cfg(unix)]
async fn assert_private_perms(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = tokio::fs::metadata(path)
        .await
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "{} must be owner-only", path.display());
}

#[cfg(not(unix))]
async fn assert_private_perms(_path: &Path) {}

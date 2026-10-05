//! M5 Task 8 e2e — the `clis` fleet app driven through the real
//! `remotease serve` binary and its real capability spine: `open_platform`
//! must register the app's four caps plus the `inventory.clis.*`
//! primitives they consume, then
//!
//!   vps.import (password auth) → `GET /api/capabilities` carries the
//!   fleet surface → `clis.list` probes the catalog and persists the
//!   `clis` scope row → `clis.install` runs the durable job →
//!   `inventory.clis.get` shows the merged state → a second `clis.list`
//!   agrees.
//!
//! The "VPS" is the scripted in-process russh `TestServer`: every
//! `ssh.exec` is a real SSH exec channel, but command results are
//! modelled by matching the exact generated `script_cmd` payloads —
//! like the dev e2e's fallback — so no node/npm/pip download ever runs.
//! The scripted probe answers installed/installed-version lines only
//! after the matching install command has actually executed on the box.

use std::process::Stdio;
use std::time::{Duration, Instant};

use remotease_ssh::testserver::TestServer;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const ROOT_PASSWORD: &str = "e2e-root-password";
const VPS_NAME: &str = "e2e-fleet-box";
const SESSION_TOKEN: &str = "e2e-session-token-32chars-padding!!!";
/// The version the scripted box reports once `claude --version` would
/// answer — the probe line the install job's re-probe must merge.
const CLAUDE_VERSION: &str = "2.1.5-fake";

// ── the serve harness (same shape as the Task-13 e2e) ───────────────

struct Serve {
    child: tokio::process::Child,
    base: String,
    _data_dir: TempDir,
    _home: TempDir,
}

impl Serve {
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
            .env("REMOTEASE_HOME", home.path())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn remotease serve");

        Self {
            child,
            base: format!("http://{bind}"),
            _data_dir: data_dir,
            _home: home,
        }
    }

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

    /// `GET /api/capabilities` — the human-visible capability listing.
    async fn capabilities(&self) -> Vec<String> {
        let resp = self
            .client
            .get(format!("{}/api/capabilities", self.base))
            .bearer_auth(SESSION_TOKEN)
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        body.as_array()
            .expect("capabilities is a list")
            .iter()
            .filter_map(|m| m["name"].as_str().map(str::to_string))
            .collect()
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

    /// Poll the job row until its state tag equals `want`; panics on
    /// `failed` or the deadline.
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

// ── the scripted box ────────────────────────────────────────────────

/// The scripted exec behavior. State is modelled the dev_e2e way: a
/// tool counts as installed only once its exact generated install
/// command has run on the box — the composite probe and the job's
/// single-tool re-probe then answer from that history. Every generated
/// script crosses as `echo '<b64>' | base64 -d | bash -s`, so equality
/// on the transported command is exact, not a pattern match.
fn scripted_shell() -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    use remotease_app_clis::core;
    use remotease_app_dev::core::script_cmd;

    let claude = core::tool("claude-code").expect("catalog entry");
    let probe_cmd = script_cmd(&core::probe_script());
    let install_cmd = script_cmd(&core::install_script(claude));
    let probe_one_cmd = script_cmd(&core::probe_one(claude));

    move |cmd: &str, prior: &[String]| {
        let installed = prior.contains(&install_cmd);
        match cmd {
            "uname -sm" => (0, "Linux x86_64\n".to_string(), String::new()),
            "cat /etc/os-release" => (0, "ID=ubuntu\n".to_string(), String::new()),
            "ss -tln" => (0, "LISTEN 0 128 0.0.0.0:22\n".to_string(), String::new()),
            // `ssh.probe`'s verify exec; anything else unlisted succeeds.
            "true" => (0, String::new(), String::new()),
            _ if cmd == probe_cmd => {
                // The `name\tversion` protocol: claude's line carries the
                // version only after its install ran.
                let claude_line = if installed {
                    format!("claude-code\t{CLAUDE_VERSION}\n")
                } else {
                    "claude-code\t\n".to_string()
                };
                (
                    0,
                    format!("{claude_line}codex\t\ngemini-cli\t\naider\t\n"),
                    String::new(),
                )
            }
            _ if cmd == install_cmd => (
                0,
                "remotease-clis: claude-code installed\n".to_string(),
                String::new(),
            ),
            _ if cmd == probe_one_cmd => {
                if installed {
                    (0, format!("claude-code\t{CLAUDE_VERSION}\n"), String::new())
                } else {
                    (0, "claude-code\t\n".to_string(), String::new())
                }
            }
            _ => (0, String::new(), String::new()),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clis_list_and_install_through_the_scripted_server() {
    let server = TestServer::start_scripted(ROOT_PASSWORD, true, scripted_shell()).await;
    let serve = Serve::start().await;
    let api = Api::new(&serve.base);

    // ── registration: open_platform put the app and its required
    //    platform caps on the spine ──
    let names = api.capabilities().await;
    for expected in [
        "clis.list",
        "clis.install",
        "clis.upgrade",
        "clis.remove",
        "inventory.clis.get",
        "inventory.clis.set",
        "inventory.clis.remove",
        "inventory.clis.list",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "{expected} not registered: {names:?}"
        );
    }

    // ── import the scripted box on its password ──
    let out = api
        .cap(
            "vps.import",
            json!({
                "ip": "127.0.0.1",
                "ssh_port": server.addr.port(),
                "root_password": ROOT_PASSWORD,
                "name": VPS_NAME,
            }),
        )
        .await;
    assert_eq!(out["vps"]["status"], "reachable", "{out}");
    let vps_id = out["vps"]["id"].as_i64().expect("vps id");

    // ── clis.list: the whole catalog reports absent, and the clis
    //    scope row persists the observed empty state ──
    let out = api.cap("clis.list", json!({ "vps_id": vps_id })).await;
    let tools = out["tools"].as_array().expect("tools list");
    assert_eq!(tools.len(), 4, "the whole catalog answers: {tools:?}");
    for t in tools {
        assert_eq!(t["installed"], json!(false), "{t}");
        assert_eq!(t["version"], Value::Null, "{t}");
    }
    let out = api
        .cap("inventory.clis.get", json!({ "vps_id": vps_id }))
        .await;
    assert_eq!(
        out["record"]["tools"].as_array().map(Vec::len),
        Some(0),
        "stored row: {}",
        out["record"]
    );
    assert!(out["record"]["probed_at"].as_str().is_some());

    // ── clis.install: durable job → done → the re-probe's version
    //    lands in the stored row ──
    let out = api
        .cap(
            "clis.install",
            json!({ "vps_id": vps_id, "tool": "claude-code" }),
        )
        .await;
    let job_id = out["job_id"].as_i64().expect("job_id");
    api.wait_job(job_id, "done").await;
    let result = api.job_result(job_id).await;
    assert_eq!(result["tool"], json!("claude-code"), "{result}");
    assert_eq!(result["installed"], json!(true), "{result}");
    assert_eq!(result["version"], json!(CLAUDE_VERSION), "{result}");

    let out = api
        .cap("inventory.clis.get", json!({ "vps_id": vps_id }))
        .await;
    let stored = out["record"]["tools"].as_array().unwrap();
    assert_eq!(stored.len(), 1, "stored row: {}", out["record"]);
    assert_eq!(stored[0]["name"], json!("claude-code"));
    assert_eq!(stored[0]["version"], json!(CLAUDE_VERSION));

    // ── a second probe agrees with the stored state ──
    let out = api.cap("clis.list", json!({ "vps_id": vps_id })).await;
    let tools = out["tools"].as_array().unwrap();
    let claude = tools.iter().find(|t| t["name"] == "claude-code").unwrap();
    assert_eq!(claude["installed"], json!(true));
    assert_eq!(claude["version"], json!(CLAUDE_VERSION));
}

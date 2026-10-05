//! M5 Task 8 e2e — a remote agent shell's golden path end to end:
//!
//!   vps.import → deploy key installed → `POST /api/shells {vps_id}`
//!   spawns the real `ssh -tt -R …` under the pty → xterm-style I/O
//!   round-trips over `/ws/shells/{id}` → a resize control message
//!   propagates through OpenSSH to the remote pty → the box's MCP
//!   handshake + `tools/list` rides the `-R` forward into
//!   `POST /mcp/{token}` → `DELETE /api/shells/{id}` revokes the token
//!   (404) and tears the forward down.
//!
//! The "VPS" must be the docker fake-vps (`scripts/fake-vps.Dockerfile`,
//! stock OpenSSH): only a real sshd services `-tt` pty allocation and the
//! `-R` remote forward the transport depends on — the in-process russh
//! server emulates neither, so the test skips when docker is absent.
//! No real MCP-capable CLI is installed on the box either: `cli: "sh"`
//! spawns a plain remote `sh`, and the MCP round-trip is driven by the
//! box's own `curl` reading the session-scoped `~/.remotease/mcp-<id>.json`
//! exactly as a CLI's MCP client config would.

use std::process::Stdio;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::io::AsyncReadExt;
use tokio_tungstenite::tungstenite::Message;

const ROOT_PASSWORD: &str = "e2e-root-password";
const VPS_NAME: &str = "e2e-shell-box";
const IMAGE: &str = "remotease-e2e-fake-vps";
const SESSION_TOKEN: &str = "e2e-session-token-32chars-padding!!!";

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
            // `dirs::home_dir` reads no env on Windows — the managed-file
            // root (`keys/`, `known_hosts`) moves via the explicit
            // override so key material lands under the temp home on
            // every OS.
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
}

// ── the docker fake-vps (real sshd — no in-process substitute) ──────

/// `docker rm -f` on drop: the container outlives no test.
struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let container = self.0.clone();
            handle.spawn(async move {
                let _ = tokio::process::Command::new("docker")
                    .args(["rm", "-f", &container])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            });
        } else {
            let _ = std::process::Command::new("docker")
                .args(["rm", "-f", &self.0])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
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
    let scripts = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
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
/// loopback port. `None` when docker or the image build is unavailable —
/// the test skips: a remote shell needs a real sshd's pty and `-R`
/// forward, which nothing in-process emulates.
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
        eprintln!("remote_shell_e2e: docker image build failed — skipping");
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
            eprintln!("remote_shell_e2e: container never started sshd — skipping");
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

/// `docker exec` output (stdout+stderr) — the box-side view.
async fn docker_exec(container: &str, argv: &[&str]) -> String {
    let out = tokio::process::Command::new("docker")
        .arg("exec")
        .arg(container)
        .args(argv)
        .output()
        .await
        .expect("docker exec");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

async fn docker_exec_status(container: &str, argv: &[&str]) -> bool {
    tokio::process::Command::new("docker")
        .arg("exec")
        .arg(container)
        .args(argv)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
}

// ── helpers ─────────────────────────────────────────────────────────

/// Drain binary WS frames until `needle` appears in the accumulated
/// bytes or the deadline passes. Returns everything seen.
async fn read_pty_until(
    ws: &mut futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
    needle: &[u8],
    deadline: Duration,
) -> Vec<u8> {
    let mut buf = Vec::new();
    let end = Instant::now() + deadline;
    loop {
        if buf.windows(needle.len()).any(|w| w == needle) {
            return buf;
        }
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return buf;
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => buf.extend_from_slice(&bytes),
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) | Ok(None) | Err(_) => return buf,
        }
    }
}

/// The box-side MCP handshake through the `-R` forward: initialize →
/// initialized notification → `tools/list`, exactly the streamable-HTTP
/// sequence a CLI's MCP client runs against the `mcp.json` URL. Curl is
/// real in the fake-vps image; the response is SSE (`json_response` off
/// in rmcp's default config), so assertions grep the `data:` payload.
fn mcp_curl_script(url: &str) -> String {
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "e2e", "version": "0.0.0"},
        },
    });
    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
    format!(
        r#"set -e
init=$(curl -sS -i -X POST \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  --max-time 15 -d '{init}' '{url}')
printf '%s\n' "$init"
sid=$(printf '%s\n' "$init" | tr -d '\r' | awk 'tolower($1) == "mcp-session-id:" {{print $2}}')
test -n "$sid"
curl -sS -X POST \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2025-03-26' \
  -H "Mcp-Session-Id: $sid" \
  --max-time 15 -d '{notif}' '{url}' > /dev/null
curl -sS -X POST \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2025-03-26' \
  -H "Mcp-Session-Id: $sid" \
  --max-time 15 -d '{list}' '{url}'
"#,
        url = url,
        init = init,
        notif = notif,
        list = list,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_shell_golden_path() {
    let Some(container) = docker_fake_vps().await else {
        eprintln!("remote_shell_e2e: docker unavailable — skipping");
        return;
    };
    let _container = Container(container.clone());
    let serve = Serve::start().await;
    let api = Api::new(&serve.base);
    let ssh_port = docker_port(&container).await;

    // ── import + key credentials (the dev_e2e key-install path: a full
    //    harden run is the lockout story, not this test's) ──
    let out = api
        .cap(
            "vps.import",
            json!({
                "ip": "127.0.0.1",
                "ssh_port": ssh_port,
                "root_password": ROOT_PASSWORD,
                "name": VPS_NAME,
            }),
        )
        .await;
    assert_eq!(out["vps"]["status"], "reachable", "{out}");
    let vps_id = out["vps"]["id"].as_i64().expect("vps id");
    let password_ref = out["vps"]["password_ref"]
        .as_str()
        .expect("password ref")
        .to_string();

    let out = api
        .cap("secrets.new_key", json!({ "label": "e2e-remote-shell" }))
        .await;
    let key_ref = out["ref"].as_str().expect("key ref").to_string();
    let public_key = out["public_key"].as_str().expect("public key");
    let out = api
        .cap(
            "ssh.exec",
            json!({
                "vps_id": vps_id,
                "cmd": format!(
                    "mkdir -p \"$HOME/.ssh\" && printf '%s\\n' '{public_key}' >> \"$HOME/.ssh/authorized_keys\""
                ),
            }),
        )
        .await;
    assert_eq!(out["exit_code"], json!(0), "pubkey install: {out}");
    api.cap(
        "inventory.vps.set_credentials",
        json!({
            "id": vps_id,
            "ssh_user": "root",
            "key_ref": key_ref,
            "password_ref": password_ref,
        }),
    )
    .await;

    // ── open the remote shell: probe → pin → keyfile/known_hosts →
    //    bootstrap → `ssh -tt -R` under the pty ──
    let resp = api
        .client
        .post(format!("{}/api/shells", api.base))
        .bearer_auth(SESSION_TOKEN)
        .json(&json!({ "cli": "sh", "vps_id": vps_id }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(json!(null));
    assert!(status.is_success(), "open shell returned {status}: {body}");
    let shell_id = body["id"].as_str().expect("shell id").to_string();

    // ── pty round-trip over the WS bridge: the marker is arithmetic
    //    output, so it appears only if the remote `sh` ran it ──
    let ws_url = format!(
        "{}/ws/shells/{shell_id}?token={SESSION_TOKEN}",
        serve.base.replacen("http://", "ws://", 1)
    );
    let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .expect("ws connect");
    let (mut sender, mut receiver) = ws.split();

    sender
        .send(Message::Text("echo $((1333+337))\r".into()))
        .await
        .unwrap();
    let buf = read_pty_until(&mut receiver, b"1670", Duration::from_secs(20)).await;
    assert!(
        buf.windows(4).any(|w| w == b"1670"),
        "no remote echo output: {}",
        String::from_utf8_lossy(&buf)
    );

    // ── resize: the control message propagates through OpenSSH's
    //    window-change to the remote pty ──
    sender
        .send(Message::Text(
            json!({ "resize": { "cols": 132, "rows": 43 } })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    sender
        .send(Message::Text("stty size\r".into()))
        .await
        .unwrap();
    let buf = read_pty_until(&mut receiver, b"43 132", Duration::from_secs(20)).await;
    assert!(
        buf.windows(6).any(|w| w == b"43 132"),
        "remote pty did not resize: {}",
        String::from_utf8_lossy(&buf)
    );

    // ── remote MCP `tools/list` through the -R forward: the session
    //    URL lives in the box's mcp.json (the only credential the box
    //    holds), and the tools list proves the app's caps ride the
    //    bridge ──
    let mcp_json = docker_exec(
        &container,
        &["cat", &format!("/root/.remotease/mcp-{shell_id}.json")],
    )
    .await;
    let cfg: Value =
        serde_json::from_str(&mcp_json).unwrap_or_else(|e| panic!("mcp.json: {e}: {mcp_json}"));
    let mcp_url = cfg["mcpServers"]["remotease"]["url"]
        .as_str()
        .expect("mcp.json carries the forward URL")
        .to_string();
    assert!(
        mcp_url.starts_with("http://127.0.0.1:") && mcp_url.contains("/mcp/"),
        "mcp.json url: {mcp_url}"
    );
    let token = mcp_url.rsplit('/').next().unwrap().to_string();

    let script = mcp_curl_script(&mcp_url);
    let deadline = Instant::now() + Duration::from_secs(45);
    let tools_out = loop {
        let out = docker_exec(&container, &["sh", "-c", &script]).await;
        if out.contains("\"tools\"") {
            break out;
        }
        assert!(
            Instant::now() < deadline,
            "MCP handshake through the forward never produced tools/list: {out}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    assert!(
        tools_out.contains("clis.list"),
        "tools/list through the forward must carry the fleet caps: {tools_out}"
    );

    // ── close: the token is revoked (the same URL 404s on the API)
    //    and the box-side forward dies with the ssh child ──
    let resp = api
        .client
        .delete(format!("{}/api/shells/{shell_id}", api.base))
        .bearer_auth(SESSION_TOKEN)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "close shell: {}", resp.status());

    let resp = api
        .client
        .post(format!("{}/mcp/{token}", api.base))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "revoked token must 404");

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let forward_alive = docker_exec_status(
            &container,
            &[
                "sh",
                "-c",
                &format!("curl -sS --max-time 5 -o /dev/null '{mcp_url}'"),
            ],
        )
        .await;
        if !forward_alive {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "box-side -R listener still answers after close"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

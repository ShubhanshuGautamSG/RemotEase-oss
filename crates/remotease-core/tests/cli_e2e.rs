//! M13: the premium CLI's read/write surface end-to-end against a mock
//! `remotease serve` — the same approach `plugins_registry_cli.rs` uses.
//! Covers the new commands' wire paths (`GET /api/jobs`, `/api/cap/*`,
//! approval POST), the output modes (`-o plain`/`--json`), and the
//! redaction rule — secret-bearing fields must never reach stdout.
//!
//! Not covered here: `shell`/`dash` (PTY + TUI need a real terminal and
//! a real serve) and the wizards (stdin is a pipe under the test
//! harness — prompts correctly refuse).

use std::net::SocketAddr;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const TOKEN: &str = "cli-e2e-session-token";

#[derive(Clone, Default)]
struct Mock {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    approvals: Arc<Mutex<Vec<i64>>>,
    /// Job id → the job view the mock serves. `awaiting_job` returns a
    /// parked job until the approve POST arrives, then flips to done —
    /// exercising submit → watch → approve → done over plain HTTP.
    awaiting_job: Arc<Mutex<bool>>,
}

fn host_row() -> Value {
    json!({
        "id": 7, "name": "web1", "provider": "manual",
        "ip": "203.0.113.10", "ssh_port": 22, "ssh_user": "root",
        "key_ref": "sec:abc", "password_ref": "sec:pw",
        "public_token": "d41d8cd98f00b204e9800998",
        "refresh_token": "rt-abc123",
        "host_key_fp": "SHA256:xyz", "host_key": null,
        "external_id": null, "status": "reachable",
    })
}

fn job_view(id: i64, cap: &str, state: Value) -> Value {
    json!({
        "id": id, "capability": cap, "state": state,
        "checkpoint": null, "log_ref": null, "actor": "human",
        "requires_approval": false, "created_at": 0, "updated_at": 0,
    })
}

fn denied() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "code": "unauthorized" })),
    )
        .into_response()
}

fn authed(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {TOKEN}"))
}

async fn cap_handler(
    State(m): State<Mock>,
    headers: HeaderMap,
    AxPath(name): AxPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !authed(&headers) {
        return denied();
    }
    let input = body["input"].clone();
    m.calls.lock().unwrap().push((name.clone(), input.clone()));
    match name.as_str() {
        "inventory.vps.list" => Json(json!([host_row()])).into_response(),
        // The app-level cap wraps the same rows in `{vps: [...]}` —
        // `hosts list` calls this one, `resolve_vps` the bare-array one.
        "vps.list" => Json(json!({ "vps": [host_row()] })).into_response(),
        "provider.list" => Json(json!([
            {"id": "hetzner", "name": "Hetzner", "linked": true, "regions": ["fsn1"]},
            {"id": "digitalocean", "name": "DigitalOcean", "linked": false, "regions": []},
        ]))
        .into_response(),
        "localvm.list" => Json(json!({"vms": [
            {"name": "sandbox", "state": "running", "cpus": 2, "memory_mb": 2048},
            {"name": "old", "state": "stopped", "cpus": 1, "memory_mb": 1024},
        ]}))
        .into_response(),
        "plugin.list" => Json(json!({"plugins": [
            {"id": "metrics", "name": "Metrics", "version": "1.0.0",
             "publisher": "acme", "capabilities": ["metrics.collect"],
             "required_caps": ["vps.list"], "consented": true,
             "wasm_sha256": "ab12"},
        ]}))
        .into_response(),
        "backlog.list" => Json(json!({"entries": [
            {"id": 7, "status": "open", "priority": "high", "seen": 3,
             "title": "Schedule nightly snapshots"},
        ]}))
        .into_response(),
        "backlog.export" => Json(json!({
            "format": input["format"], "count": 1,
            "document": "# Remotease feature backlog\n",
        }))
        .into_response(),
        "backlog.update" => Json(
            json!({"entry": {"id": input["id"], "status": input["status"],
            "title": "Schedule nightly snapshots"}}),
        )
        .into_response(),
        "secrets.put" => Json(json!({ "ref": "key:01TESTREF" })).into_response(),
        "inventory.vps.add" => {
            let mut row = host_row();
            row["id"] = json!(9);
            row["name"] = input["name"].clone();
            Json(row).into_response()
        }
        "vps.probe" => Json(json!({ "reachable": true })).into_response(),
        // A job-submitting cap: parks awaiting approval once, then done.
        "vps.harden" => {
            *m.awaiting_job.lock().unwrap() = true;
            Json(json!({ "job_id": 42 })).into_response()
        }
        // Anything else echoes its input — `cap --input` coverage.
        _ => Json(json!({ "echo": input })).into_response(),
    }
}

async fn jobs_list(State(m): State<Mock>, headers: HeaderMap) -> Response {
    if !authed(&headers) {
        return denied();
    }
    let awaiting = *m.awaiting_job.lock().unwrap();
    let state = if awaiting {
        json!({"state": "awaiting", "step": "apply-changes"})
    } else {
        json!({"state": "done"})
    };
    // `GET /api/jobs` serves a bare array of JobView rows.
    Json(json!([
        job_view(42, "vps.harden", state),
        job_view(
            3,
            "vps.probe",
            json!({"state": "failed", "error": "unreachable"})
        ),
    ]))
    .into_response()
}

async fn job_get(State(m): State<Mock>, headers: HeaderMap, AxPath(id): AxPath<i64>) -> Response {
    if !authed(&headers) {
        return denied();
    }
    if id == 77 {
        // Parked job on a serve that has a passkey enrolled (see job_approve).
        return Json(job_view(
            77,
            "vps.harden",
            json!({"state": "awaiting", "step": "lockout"}),
        ))
        .into_response();
    }
    if id != 42 && id != 3 {
        return (StatusCode::NOT_FOUND, Json(json!({"code": "not_found"}))).into_response();
    }
    let awaiting = *m.awaiting_job.lock().unwrap() && id == 42;
    let state = if awaiting {
        json!({"state": "awaiting", "step": "apply-changes"})
    } else if id == 42 {
        json!({"state": "done"})
    } else {
        json!({"state": "failed", "error": "unreachable"})
    };
    Json(job_view(
        id,
        if id == 42 { "vps.harden" } else { "vps.probe" },
        state,
    ))
    .into_response()
}

async fn job_approve(
    State(m): State<Mock>,
    headers: HeaderMap,
    AxPath(id): AxPath<i64>,
) -> Response {
    if !authed(&headers) {
        return denied();
    }
    // Job 77 stands for a serve with a passkey enrolled: the token alone
    // is refused, exactly as remotease-web answers.
    if id == 77 {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"code": "passkey_required", "message": "approving destructive jobs needs your passkey"})),
        )
            .into_response();
    }
    m.approvals.lock().unwrap().push(id);
    *m.awaiting_job.lock().unwrap() = false;
    Json(json!({"ok": true})).into_response()
}

async fn job_log() -> Response {
    Json(json!({ "lines": ["hardening step 1", "hardening step 2"] })).into_response()
}

async fn job_result(AxPath(id): AxPath<i64>) -> Response {
    Json(json!({ "result": { "job": id, "outcome": "hardened" } })).into_response()
}

async fn caps_list(headers: HeaderMap) -> Response {
    if !authed(&headers) {
        return denied();
    }
    Json(json!([
        {"name": "ssh.exec", "flags": {}, "schema": {"input": {}, "output": {}}},
        {"name": "vps.harden", "flags": {}, "schema": {"input": {}, "output": {}}},
    ]))
    .into_response()
}

async fn health() -> Response {
    Json(json!({"ok": true})).into_response()
}

async fn serve_mock() -> (SocketAddr, Mock) {
    let m = Mock::default();
    let app = Router::new()
        .route("/api/health", get(health))
        .route("/api/capabilities", get(caps_list))
        .route("/api/cap/{name}", post(cap_handler))
        .route("/api/jobs", get(jobs_list))
        .route("/api/jobs/{id}", get(job_get))
        .route("/api/jobs/{id}/approve", post(job_approve))
        .route("/api/jobs/{id}/log", get(job_log))
        .route("/api/jobs/{id}/result", get(job_result))
        .with_state(m.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, m)
}

async fn data_dir_for(addr: SocketAddr) -> TempDir {
    let dir = tempdir().unwrap();
    tokio::fs::write(
        dir.path().join("config.json"),
        serde_json::to_string_pretty(&json!({
            "bind": addr.to_string(),
            "session_token": TOKEN,
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    dir
}

async fn cli(dir: &TempDir, args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_remotease"))
        .arg("--data-dir")
        .arg(dir.path())
        .args(args)
        .env("HOME", dir.path())
        .env("REMOTEASE_HOME", dir.path())
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("spawn remotease cli")
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}
fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[tokio::test]
async fn hosts_list_bridged_shows_inventory_rows() {
    let (addr, _m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["hosts", "list"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("web1"), "{stdout}");
    assert!(stdout.contains("203.0.113.10"), "{stdout}");
    assert!(stdout.contains("reachable"), "{stdout}");
}

#[tokio::test]
async fn hosts_list_json_redacts_secret_fields() {
    let (addr, _m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["hosts", "list", "--json"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    let v: Value = serde_json::from_str(&stdout).expect("json output parses");
    // `{vps: [...]}` envelope — refs stay visible, material would redact.
    assert!(v["vps"].is_array(), "{stdout}");
    assert!(stdout.contains("web1"), "{stdout}");
    assert!(stdout.contains("sec:abc"), "{stdout}");
    // `*_ref` survives; `public_token`/`refresh_token` are material —
    // a `public`/`refresh` word must not rescue them.
    assert!(stdout.contains("•••"), "{stdout}");
    assert!(!stdout.contains("d41d8cd98f00b204e9800998"), "{stdout}");
    assert!(!stdout.contains("rt-abc123"), "{stdout}");
}

#[tokio::test]
async fn hosts_list_plain_is_scriptable() {
    let (addr, _m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["hosts", "list", "-o", "plain"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    // Plain mode: tab-separated rows, no borders, no ANSI.
    assert!(stdout.contains("web1\t"), "{stdout}");
    assert!(!stdout.contains('│'), "{stdout}");
    assert!(!stdout.contains('\u{1b}'), "{stdout}");
}

#[tokio::test]
async fn hosts_import_with_a_key_seals_it_and_adds_the_row_with_its_user() {
    let (addr, mock) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let key = dir.path().join("id_test");
    std::fs::write(
        &key,
        "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n",
    )
    .unwrap();

    let out = cli(
        &dir,
        &[
            "hosts",
            "import",
            "--ip",
            "203.0.113.50",
            "--ssh-port",
            "2222",
            "--name",
            "free-1",
            "--key-file",
            key.to_str().unwrap(),
            "--user",
            "ubuntu",
        ],
    )
    .await;
    assert!(
        out.status.success(),
        "stderr={:?} stdout={:?} status={:?}",
        stderr(&out),
        stdout(&out),
        out.status
    );
    let said = format!("{}{}", stdout(&out), stderr(&out));
    assert!(said.contains("imported free-1 as host #9"), "{said}");

    let calls = mock.calls.lock().unwrap().clone();
    let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();
    assert!(
        names.ends_with(&["secrets.put", "vps.list", "inventory.vps.add", "vps.probe"]),
        "{names:?}"
    );
    assert!(
        !names.contains(&"vps.import"),
        "no password flow for key imports"
    );
    let put = &calls.iter().find(|(n, _)| n == "secrets.put").unwrap().1;
    assert_eq!(put["kind"], json!("key"));
    let add = &calls
        .iter()
        .find(|(n, _)| n == "inventory.vps.add")
        .unwrap()
        .1;
    assert_eq!(add["ssh_user"], json!("ubuntu"));
    assert_eq!(add["ssh_port"], json!(2222));
    assert_eq!(add["key_ref"], json!("key:01TESTREF"));
    // Only the opaque ref reaches the row; the key text never does.
    assert!(!add.to_string().contains("OPENSSH"));
}

#[tokio::test]
async fn hosts_import_refuses_an_address_that_is_already_a_working_box() {
    let (addr, mock) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(
        &dir,
        &[
            "hosts",
            "import",
            "--ip",
            "203.0.113.10",
            "--password",
            "pw",
        ],
    )
    .await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("already in your inventory as web1"),
        "{}",
        stderr(&out)
    );
    let calls = mock.calls.lock().unwrap().clone();
    assert!(
        !calls.iter().any(|(n, _)| n == "vps.import"),
        "a duplicate must not be added"
    );
}

#[tokio::test]
async fn hosts_import_rejects_port_zero() {
    let (addr, _mock) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(
        &dir,
        &[
            "hosts",
            "import",
            "--ip",
            "203.0.113.50",
            "--ssh-port",
            "0",
            "--password",
            "pw",
        ],
    )
    .await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("SSH port must be"),
        "{}",
        stderr(&out)
    );
}

#[tokio::test]
async fn hosts_import_refuses_a_file_that_is_not_a_private_key() {
    let (addr, mock) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let not_key = dir.path().join("notes.txt");
    std::fs::write(&not_key, "hello").unwrap();
    let out = cli(
        &dir,
        &[
            "hosts",
            "import",
            "--ip",
            "203.0.113.50",
            "--key-file",
            not_key.to_str().unwrap(),
        ],
    )
    .await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("does not look like a private key"),
        "{}",
        stderr(&out)
    );
    assert!(
        mock.calls.lock().unwrap().is_empty(),
        "nothing is sent for a bad key file"
    );
}

#[tokio::test]
async fn token_show_prints_the_sign_in_token_and_nothing_else() {
    let (addr, _mock) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["token", "show"]).await;
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out).trim(), TOKEN);
}

#[tokio::test]
async fn print_token_works_on_either_side_of_the_subcommand_and_alone() {
    let (addr, _mock) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    // Bare `remotease --print-token` must give the token, not the overview.
    let out = cli(&dir, &["--print-token"]).await;
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stdout(&out).contains(&format!("session token: {TOKEN}")),
        "{}",
        stdout(&out)
    );
    // And the flag is accepted after a subcommand (it used to be an error).
    let out = cli(&dir, &["status", "--print-token"]).await;
    assert!(
        !stderr(&out).contains("unexpected argument"),
        "{}",
        stderr(&out)
    );
}

#[tokio::test]
async fn the_overview_points_at_localhost_so_passkeys_work() {
    let (addr, _mock) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &[]).await;
    assert!(
        stdout(&out).contains("http://localhost:"),
        "{}",
        stdout(&out)
    );
    assert!(
        !stdout(&out).contains("http://127.0.0.1"),
        "{}",
        stdout(&out)
    );
}

#[tokio::test]
async fn providers_list_shows_link_state() {
    let (addr, _m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["providers", "list"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("hetzner"), "{stdout}");
    assert!(stdout.contains("digitalocean"), "{stdout}");
}

#[tokio::test]
async fn backlog_list_export_and_triage() {
    let (addr, m) = serve_mock().await;
    let dir = data_dir_for(addr).await;

    let out = cli(&dir, &["backlog", "list"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("Schedule nightly snapshots"),
        "{}",
        stdout(&out)
    );

    // No --to: the document itself is stdout, so it pipes cleanly.
    let out = cli(&dir, &["backlog", "export"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(stdout(&out), "# Remotease feature backlog\n");

    let file = dir.path().join("backlog.json");
    let out = cli(
        &dir,
        &[
            "backlog",
            "export",
            "--format",
            "json",
            "--to",
            file.to_str().unwrap(),
        ],
    )
    .await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "# Remotease feature backlog\n"
    );

    let out = cli(&dir, &["backlog", "dismiss", "7"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let calls = m.calls.lock().unwrap().clone();
    assert!(calls.contains(&("backlog.export".to_string(), json!({"format": "json"}))));
    assert!(calls.contains(&(
        "backlog.update".to_string(),
        json!({"id": 7, "status": "wontfix"})
    )));
}

#[tokio::test]
async fn vm_list_shows_state() {
    let (addr, _m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["vm", "list"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("sandbox"), "{stdout}");
    assert!(stdout.contains("running"), "{stdout}");
}

#[tokio::test]
async fn approving_a_passkey_protected_job_points_to_the_browser() {
    let (addr, m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["-y", "jobs", "approve", "77"]).await;
    assert!(!out.status.success(), "must not report success");
    let err = stderr(&out);
    assert!(err.contains("needs your passkey"), "{err}");
    assert!(
        err.contains(&format!("http://localhost:{}", addr.port())),
        "{err}"
    );
    assert!(m.approvals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn jobs_list_and_show() {
    let (addr, _m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["jobs", "list", "--all"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("vps.harden"), "{}", stdout(&out));

    let out = cli(&dir, &["jobs", "show", "3"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("vps.probe"), "{stdout}");
    assert!(stdout.contains("unreachable"), "{stdout}");
}

#[tokio::test]
async fn jobs_log_prints_lines() {
    let (addr, _m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["jobs", "log", "42"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("hardening step 1"), "{stdout}");
    assert!(stdout.contains("hardening step 2"), "{stdout}");
}

/// The whole point of the job UX: `hosts harden` submits, the job parks
/// awaiting, `-y` auto-approves, the run ends done with the result.
#[tokio::test]
async fn hosts_harden_submit_watch_approve_done() {
    let (addr, m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["hosts", "harden", "web1", "-y"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    // The cap was invoked with the resolved vps_id …
    let calls = m.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|(n, i)| n == "vps.harden" && i["vps_id"] == 7),
        "calls: {calls:?}"
    );
    // … and the approval POST fired once.
    assert_eq!(m.approvals.lock().unwrap().as_slice(), &[42]);
    // Success chrome is stderr; the run completed only if we got here.
    assert!(
        stderr(&out).contains("hardened"),
        "stderr: {}",
        stderr(&out)
    );
}

/// Without `-y` and with no TTY the run must not silently approve — it
/// bails with the manual `jobs approve` hint.
#[tokio::test]
async fn hosts_harden_non_tty_parks() {
    let (addr, m) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["hosts", "harden", "web1"]).await;
    assert!(!out.status.success());
    let stderr = stderr(&out);
    assert!(stderr.contains("jobs approve 42"), "stderr: {stderr}");
    assert!(m.approvals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cap_describe_and_invoke() {
    let (addr, m) = serve_mock().await;
    let dir = data_dir_for(addr).await;

    let out = cli(&dir, &["cap"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("ssh.exec"), "{}", stdout(&out));

    let out = cli(&dir, &["cap", "mycap.echo", "--input", "{\"hi\": 1}"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let calls = m.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|(n, i)| n == "mycap.echo" && i == &json!({"hi": 1})),
        "calls: {calls:?}"
    );
}

/// Commands that need a serve fail loudly with a pointer to it.
#[tokio::test]
async fn shell_and_dash_require_serve() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let dir = data_dir_for(addr).await;
    for args in [&["shell", "list"][..], &["dash"][..]] {
        let out = cli(&dir, args).await;
        assert!(!out.status.success(), "{args:?} must fail without serve");
        assert!(
            stderr(&out).contains("remotease serve"),
            "{args:?} stderr: {}",
            stderr(&out)
        );
    }
}

/// `completions` needs no config or data dir at all.
#[tokio::test]
async fn completions_emits_a_script() {
    let dir = tempdir().unwrap();
    let out = cli(&dir, &["completions", "bash"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("remotease"), "{}", stdout(&out));
}

/// The bearer token is the only credential — wrong token → 401 surfaced
/// as a clean error, not a panic or a hang.
#[tokio::test]
async fn wrong_token_fails_clean() {
    let (addr, _m) = serve_mock().await;
    let dir = tempdir().unwrap();
    tokio::fs::write(
        dir.path().join("config.json"),
        serde_json::to_string_pretty(&json!({
            "bind": addr.to_string(),
            "session_token": "wrong-token",
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    let out = cli(&dir, &["hosts", "list"]).await;
    // Bridged (health passes — it's unauthenticated) but the cap call 401s.
    assert!(!out.status.success());
    let stderr = stderr(&out);
    assert!(!stderr.is_empty());
}

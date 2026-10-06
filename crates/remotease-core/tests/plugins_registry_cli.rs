//! M10 Task 3: `remotease plugins search|install <id>|update <id>|outdated`
//! drive the signed-catalog capabilities through the running `serve`'s
//! HTTP API — the same `/api/cap/*` + `/api/jobs/*` surface the UI uses.
//!
//! A real serve can't verify a fixture index (the release private key
//! never leaves CI), so these tests point a tempdir config's `bind` at
//! a mock API and exercise the CLI's client, output, and job-wait loop
//! end to end. The mock asserts the bearer token — the session token is
//! the only credential these calls carry, never logged or echoed.

use std::collections::HashMap;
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

const TOKEN: &str = "registry-cli-test-token";

/// job id → (capability, `state` object, result) as `/api/jobs` serves it.
type JobMap = HashMap<i64, (String, Value, Value)>;

#[derive(Clone, Default)]
struct MockState {
    /// (cap name, input) in call order — asserts what the CLI sent.
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    jobs: Arc<Mutex<JobMap>>,
}

fn index_body() -> Value {
    json!({
        "generated_at": 1_700_000_000,
        "source": "https://example.test/plugins-index.json",
        "entries": [
            {
                "id": "new-tool", "name": "New Tool", "version": "1.2.0",
                "publisher": "acme",
                "wasm_url": "https://example.test/new-tool.wasm",
                "wasm_sha256": "f00d", "sig": "acme:c2ln", "abi": 1,
                "required_caps": ["vps.list"],
                "description": "A fresh catalog plugin",
                "homepage": null,
            },
            {
                "id": "shady", "name": "Shady Tool", "version": "0.0.1",
                "publisher": "mallory",
                "wasm_url": "https://example.test/shady.wasm",
                "wasm_sha256": "badd", "sig": "mallory:c2ln", "abi": 1,
                "required_caps": [],
                "description": "Signed by an untrusted publisher",
                "homepage": null,
            },
        ],
    })
}

fn bad_request(code: &str, message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "code": code, "message": message })),
    )
        .into_response()
}

async fn cap_handler(
    State(state): State<MockState>,
    headers: HeaderMap,
    AxPath(name): AxPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| v != format!("Bearer {TOKEN}"))
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "code": "unauthorized" })),
        )
            .into_response();
    }
    let input = body["input"].clone();
    state
        .calls
        .lock()
        .unwrap()
        .push((name.clone(), input.clone()));
    let pid = input["plugin_id"].as_str().unwrap_or_default();
    match name.as_str() {
        "plugin.index" => Json(index_body()).into_response(),
        "plugin.outdated" => Json(json!({
            "updates": [
                {"plugin_id": "metrics", "installed_version": "1.0.0",
                 "latest_version": "2.0.0", "kind": "outdated"},
                {"plugin_id": "hello", "installed_version": "1.0.0",
                 "latest_version": "1.0.0", "kind": "drifted"},
            ],
        }))
        .into_response(),
        "plugin.install" | "plugin.update" => {
            if pid.is_empty() {
                return bad_request("invalid_input", "plugin_id must be a string");
            }
            if pid == "drifted" {
                return bad_request(
                    "invalid_input",
                    "plugin drifted has drifted from the catalog — \
                     remove it and re-install deliberately",
                );
            }
            let mut jobs = state.jobs.lock().unwrap();
            let id = jobs.len() as i64 + 7;
            if pid == "broken" {
                jobs.insert(
                    id,
                    (
                        name.clone(),
                        json!({"state": "failed",
                               "error": "plugin broken wasm sha256 mismatch — nothing installed"}),
                        Value::Null,
                    ),
                );
            } else {
                jobs.insert(
                    id,
                    (
                        name.clone(),
                        json!({"state": "done"}),
                        json!({
                            "plugin_id": pid,
                            "version": "1.2.0",
                            "wasm_sha256": "ab12",
                            "signature": "verified",
                            "publisher": "acme",
                            "consented": false,
                            "awaiting_consent": true,
                            "listed": true,
                        }),
                    ),
                );
            }
            Json(json!({ "job_id": id })).into_response()
        }
        _ => bad_request("not_found", "unknown capability"),
    }
}

async fn job_handler(State(state): State<MockState>, AxPath(id): AxPath<i64>) -> Response {
    let jobs = state.jobs.lock().unwrap();
    match jobs.get(&id) {
        Some((cap, job_state, _)) => Json(json!({
            "id": id,
            "capability": cap,
            "state": job_state,
            "checkpoint": null,
            "log_ref": null,
            "actor": "human",
            "requires_approval": false,
            "created_at": 0,
            "updated_at": 0,
        }))
        .into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "code": "not_found" }))).into_response(),
    }
}

/// The CLI's job-watch falls back to polling `GET /api/jobs/{id}` +
/// `/log` when the WS upgrade can't complete (this mock serves no WS) —
/// the log is empty in every scenario here, but the route must exist.
async fn job_log_handler() -> Response {
    Json(json!({ "lines": [] })).into_response()
}

async fn job_result_handler(State(state): State<MockState>, AxPath(id): AxPath<i64>) -> Response {
    let jobs = state.jobs.lock().unwrap();
    match jobs.get(&id) {
        Some((_, _, result)) => Json(json!({ "result": result })).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "code": "not_found" }))).into_response(),
    }
}

/// A mock `remotease serve` API on a loopback port.
async fn serve_mock() -> (SocketAddr, MockState) {
    let state = MockState::default();
    let app = Router::new()
        .route("/api/health", get(|| async { Json(json!({"ok": true})) }))
        .route("/api/cap/{name}", post(cap_handler))
        .route("/api/jobs/{id}", get(job_handler))
        .route("/api/jobs/{id}/log", get(job_log_handler))
        .route("/api/jobs/{id}/result", get(job_result_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, state)
}

/// A tempdir data dir whose `config.json` points `bind` at `addr`.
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

/// Run the real `remotease` binary; HOME is redirected so nothing the
/// command touches escapes the tempdir.
async fn cli(dir: &TempDir, args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_remotease"))
        .arg("--data-dir")
        .arg(dir.path())
        .args(args)
        .env("HOME", dir.path())
        .env("REMOTEASE_HOME", dir.path())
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
async fn plugins_search_lists_catalog_entries() {
    let (addr, state) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["plugins", "search"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("new-tool"), "{stdout}");
    assert!(stdout.contains("shady"), "{stdout}");
    assert!(
        stdout.contains("example.test/plugins-index.json"),
        "{stdout}"
    );
    assert_eq!(state.calls.lock().unwrap()[0].0, "plugin.index");
}

#[tokio::test]
async fn plugins_search_filters_by_query() {
    let (addr, _state) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["plugins", "search", "shady"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("shady"), "{stdout}");
    assert!(!stdout.contains("new-tool"), "query must filter: {stdout}");
}

#[tokio::test]
async fn plugins_outdated_reports_updates() {
    let (addr, _state) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["plugins", "outdated"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("metrics"), "{stdout}");
    assert!(stdout.contains("outdated"), "{stdout}");
    assert!(stdout.contains("drifted"), "{stdout}");
}

#[tokio::test]
async fn plugins_install_by_id_waits_for_the_job() {
    let (addr, state) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["plugins", "install", "new-tool"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let stdout = stdout(&out);
    assert!(stdout.contains("new-tool"), "{stdout}");
    // The job result's signature verdict is reported — install never
    // activates, the consent gate stays human.
    assert!(stdout.contains("verified"), "{stdout}");
    assert_eq!(
        state.calls.lock().unwrap()[0],
        (
            "plugin.install".to_string(),
            json!({"plugin_id": "new-tool"})
        ),
    );
}

#[tokio::test]
async fn plugins_update_by_id() {
    let (addr, state) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["plugins", "update", "metrics"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("metrics"), "{}", stdout(&out));
    assert_eq!(
        state.calls.lock().unwrap()[0],
        ("plugin.update".to_string(), json!({"plugin_id": "metrics"})),
    );
}

#[tokio::test]
async fn plugins_install_missing_file_errors() {
    // A path that doesn't exist must fail before any registry call —
    // `plugins install <path>` stays the local-file command.
    let (addr, state) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["plugins", "install", "/nonexistent/x.wasm"]).await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("/nonexistent/x.wasm"),
        "stderr: {}",
        stderr(&out)
    );
    assert!(
        state.calls.lock().unwrap().is_empty(),
        "a missing file must not hit the registry API"
    );
}

#[tokio::test]
async fn plugins_update_drifted_fails_closed() {
    let (addr, _state) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["plugins", "update", "drifted"]).await;
    assert!(!out.status.success());
    assert!(stderr(&out).contains("drifted"), "stderr: {}", stderr(&out));
}

#[tokio::test]
async fn plugins_install_failed_job_reports_error() {
    let (addr, _state) = serve_mock().await;
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["plugins", "install", "broken"]).await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("sha256 mismatch"),
        "stderr: {}",
        stderr(&out)
    );
}

#[tokio::test]
async fn plugins_registry_commands_fail_without_serve() {
    // A closed port: nothing answers, and the error must name the
    // missing piece — `remotease serve`.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let dir = data_dir_for(addr).await;
    let out = cli(&dir, &["plugins", "search"]).await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("remotease serve"),
        "stderr: {}",
        stderr(&out)
    );
}

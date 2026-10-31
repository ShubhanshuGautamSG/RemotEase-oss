use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::{SinkExt, StreamExt};
use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::Jobs;
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler,
    JobMeta, JobRun, Registry,
};
use remotease_secrets::{SecretStore, SecretString};
use remotease_shell::{CliKind, ShellId, ShellManager};
use remotease_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "test-session-token";

struct Echo;

#[async_trait]
impl Capability for Echo {
    fn name(&self) -> &str {
        "echo"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        Ok(input)
    }
}

/// Agent-visible callers must never see this one — the `human_only` flag
/// hides it from `GET /api/agent/capabilities` exactly as it does from
/// MCP `tools/list`.
struct AdminOnly;

#[async_trait]
impl Capability for AdminOnly {
    fn name(&self) -> &str {
        "admin.only"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!(true),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            human_only: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({"ok": true}))
    }
}

struct GreeterJob;

#[async_trait]
impl JobHandler for GreeterJob {
    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.log("hello from job").await?;
        Ok(json!({"greeted": true}))
    }
}

async fn services(dir: &Path) -> (AppState, Inventory, Jobs) {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let secrets_dir = dir.join("secrets");
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&secrets_dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    let secrets = Arc::new(secrets);
    let jobs = Jobs::new(inventory.clone(), secrets.clone(), dir.join("job-logs"));
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    registry.register(Arc::new(Echo));
    let mcp_transport = remotease_mcp::McpHttpTransport::new(registry.clone(), inventory.clone());
    // Same wiring serve uses: the manager mints/revokes on the transport
    // the web surface resolves `POST /mcp/{token}` against.
    let shells = ShellManager::new(
        registry.clone(),
        inventory.clone(),
        jobs.clone(),
        dir.to_path_buf(),
    )
    .with_mcp_transport(mcp_transport.clone(), "127.0.0.1:18931".parse().unwrap());
    (
        AppState::new(registry, jobs.clone(), TOKEN.to_string())
            .with_shells(shells)
            .with_mcp_transport(mcp_transport),
        inventory,
        jobs,
    )
}

async fn body_json(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// The streamable-HTTP MCP surface answers either a bare JSON body or an
/// SSE frame (`event: message` + `data:` lines) — take the last `data:`
/// payload when framed.
async fn mcp_json(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let data = text
        .lines()
        .rfind(|l| l.starts_with("data:"))
        .map(|l| l.trim_start_matches("data:").trim().to_string())
        .unwrap_or(text);
    serde_json::from_str(&data).unwrap()
}

/// `POST /mcp/{token}` — the remote agent shell's MCP bridge over the ssh
/// `-R` forward. The token in the path is the only credential the box
/// holds: no platform bearer is sent, required, or accepted as a
/// substitute. Unknown and revoked tokens 404 before any `McpServer` is
/// constructed; a live token resolves to the shell's agent session id, so
/// capability calls audit as `agent:<shell id>`.
#[tokio::test]
async fn mcp_route_answers_by_mcp_token_not_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let (state, inv, _jobs) = services(dir.path()).await;
    let transport = state
        .mcp_transport
        .clone()
        .expect("services wires the MCP HTTP transport");
    let app = remotease_web::router(state);

    const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"web-test","version":"0"}}}"#;
    let post = |uri: String, body: &str| {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, "127.0.0.1:44000")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let post_session = |uri: String, body: String, session_id: &str| {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, "127.0.0.1:44000")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-session-id", session_id)
            .body(Body::from(body))
            .unwrap()
    };

    // An unknown token is 404 — and note no bearer accompanies it: the
    // route never consults the platform session token at all.
    let res = app
        .clone()
        .oneshot(post(format!("/mcp/{}", "f".repeat(32)), INIT))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let token = transport.mint("shell-web-1");
    let res = app
        .clone()
        .oneshot(post(format!("/mcp/{token}"), INIT))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let session_id = res
        .headers()
        .get("mcp-session-id")
        .expect("initialize must issue an MCP session id")
        .to_str()
        .unwrap()
        .to_string();
    let body = mcp_json(res).await;
    assert!(
        body["result"]["protocolVersion"].is_string(),
        "initialize body: {body}"
    );

    // The same session continues over the mounted route: initialized
    // notification, then a tools/call that must land in serve's registry.
    let res = app
        .clone()
        .oneshot(post_session(
            format!("/mcp/{token}"),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string(),
            &session_id,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);

    let res = app
        .clone()
        .oneshot(post_session(
            format!("/mcp/{token}"),
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{"x":7}}}"#
                .to_string(),
            &session_id,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = mcp_json(res).await;
    assert_eq!(
        body["result"]["structuredContent"],
        json!({"x": 7}),
        "tools/call body: {body}"
    );

    // Audit attributes the invoke to the shell's own agent id — the token
    // resolved to `shell-web-1`, not a forged or server-chosen session.
    let (actor,): (String,) = sqlx::query_as("SELECT actor FROM audit WHERE capability = 'echo'")
        .fetch_one(inv.pool())
        .await
        .unwrap();
    assert_eq!(actor, "agent:shell-web-1");

    // Revocation takes effect on the very next request — same URL, 404.
    assert!(transport.revoke(&token));
    let res = app
        .oneshot(post(format!("/mcp/{token}"), INIT))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn health_is_public() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await, json!({"ok": true}));
}

/// `GET /api/version` is public like `/api/health` — it reports build
/// identity (version, git sha, build date) that the UI footer already
/// shows, never secret material.
#[tokio::test]
async fn version_is_public() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/version")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    for field in ["version", "git_sha", "build_date"] {
        assert!(
            body[field].as_str().is_some_and(|s| !s.is_empty()),
            "missing or empty field {field} in {body}"
        );
    }
}

#[tokio::test]
async fn api_requires_bearer_token() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    // No header → 401.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/capabilities")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // Wrong token → 401.
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/capabilities")
                .header(header::AUTHORIZATION, "Bearer wrong")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cap_invoke_returns_output_and_audits_human() {
    let dir = tempfile::tempdir().unwrap();
    let (state, inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cap/echo")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"input":{"x":1}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await, json!({"x": 1}));

    let (actor, capability): (String, String) =
        sqlx::query_as("SELECT actor, capability FROM audit ORDER BY id DESC LIMIT 1")
            .fetch_one(inv.pool())
            .await
            .unwrap();
    assert_eq!(actor, "human");
    assert_eq!(capability, "echo");
}

#[tokio::test]
async fn capabilities_lists_registered_meta() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/capabilities")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let names: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["name"].as_str())
        .collect();
    assert_eq!(names, vec!["echo"]);
}

#[tokio::test]
async fn job_endpoints_list_get_and_approve() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let id = jobs
        .submit(
            Arc::new(GreeterJob),
            JobMeta {
                capability: "test.greet".to_string(),
                input_hash: "0".repeat(64),
                actor: Actor::Human,
                requires_approval: false,
            },
        )
        .await
        .unwrap();
    // Wait for the job to reach a terminal state.
    for _ in 0..50 {
        if matches!(
            jobs.get(id).await.unwrap().state,
            remotease_jobs::JobState::Done
        ) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/jobs")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["capability"], "test.greet");
    assert_eq!(body[0]["state"]["state"], "done");

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/jobs/{}", id.0))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await["id"], id.0);

    // Missing job → 404.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/jobs/9999")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // Approving a done job → conflict-ish error, not 2xx.
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/jobs/{}/approve", id.0))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn ws_streams_job_events() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Unauthenticated WS upgrade is rejected.
    let err = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/1"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(_)
    ));

    let id = jobs
        .submit(
            Arc::new(GreeterJob),
            JobMeta {
                capability: "test.greet".to_string(),
                input_hash: "0".repeat(64),
                actor: Actor::Human,
                requires_approval: false,
            },
        )
        .await
        .unwrap();

    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/{}?token={TOKEN}", id.0))
            .await
            .unwrap();

    // First frame is the job snapshot; then stream until `done`.
    let mut saw_done = false;
    for _ in 0..20 {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for job events")
            .expect("stream ended")
            .unwrap();
        let text = msg.into_text().unwrap();
        let event: Value = serde_json::from_str(&text).unwrap();
        if event["kind"] == "snapshot" {
            assert_eq!(event["job"]["id"], id.0);
            continue;
        }
        if event["kind"] == "state" && event["state"]["state"] == "done" {
            saw_done = true;
            break;
        }
    }
    assert!(saw_done, "never saw terminal state on ws stream");
}

#[tokio::test]
async fn ws_rejects_token_as_websocket_subprotocol() {
    // WS session tickets (M8): the session token no longer authenticates
    // a WS upgrade from the `Sec-WebSocket-Protocol` header — browsers
    // mint a single-use `?ticket=` instead, and non-browser clients use
    // `?token=`. The marker protocol still negotiates alongside a ticket;
    // the token itself is just another offer string now.
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{addr}/ws/jobs/1")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        header::HeaderValue::from_str(&format!("remotease.bearer, {TOKEN}")).unwrap(),
    );
    let err = tokio_tungstenite::connect_async(request)
        .await
        .expect_err("token-as-subprotocol must not authenticate");
    assert!(matches!(
        err,
        tokio_tungstenite::tungstenite::Error::Http(_)
    ));
}

#[tokio::test]
async fn delete_shell_kills_and_removes_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let manager = state
        .shells
        .clone()
        .expect("services wires a shell manager");
    let app = remotease_web::router(state);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/shells")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"cli":"sh"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let id = body_json(res).await["id"].as_str().unwrap().to_string();
    assert!(manager.session(&ShellId(id.clone())).is_some());

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/shells/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(manager.session(&ShellId(id.clone())).is_none());

    // A second DELETE on the gone session is a 404.
    let res = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/shells/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

/// `POST /api/shells` carrying `vps_id` opens a REMOTE shell on that box
/// through `ShellManager::open_remote` — `cwd` is then a path on the box
/// (absent → the SSH user's home), never a local spawn. An unknown box
/// surfaces as 404 and a box with no SSH key ref as 400 invalid_input —
/// open_remote's own contract — rather than a silently opened local `sh`.
#[tokio::test]
async fn open_shell_with_vps_id_goes_remote_not_local() {
    let dir = tempfile::tempdir().unwrap();
    let (state, inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let post = |body: String| {
        Request::builder()
            .method("POST")
            .uri("/api/shells")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    };

    // A vps the inventory does not know fails the remote open as
    // `not_found` — proof the request went down the remote path, since
    // a local `sh` spawn would have answered 200 with a session id.
    let res = app
        .clone()
        .oneshot(post(r#"{"cli":"sh","vps_id":4242}"#.to_string()))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(res).await["code"], "not_found");

    // A box with no key ref cannot take a remote shell — open_remote
    // rejects before any probe or spawn, so the answer is a 400, not a
    // spawned local shell.
    let keyless = inv
        .add_vps(NewVps {
            name: "keyless".to_string(),
            provider: None,
            ip: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            ssh_port: 22,
            ssh_user: "deploy".to_string(),
            key_ref: None,
            password_ref: None,
            external_id: None,
        })
        .await
        .unwrap()
        .id;
    let res = app
        .oneshot(post(format!(
            r#"{{"cli":"sh","vps_id":{keyless},"cwd":"/srv/app"}}"#
        )))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["code"], "invalid_input");
}

#[tokio::test]
async fn shell_ws_carries_raw_pty_bytes_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let manager = state
        .shells
        .clone()
        .expect("services wires a shell manager");
    let app = remotease_web::router(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let id = manager
        .open(CliKind::Sh, dir.path())
        .await
        .expect("sh shell opens");
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/shells/{}?token={TOKEN}", id.0))
            .await
            .unwrap();

    // Bytes that are not valid UTF-8 anywhere: a per-chunk lossy decode
    // would corrupt them to U+FFFD on the wire.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        (r#"printf '\377\376end'"#.to_string() + "\n").into(),
    ))
    .await
    .unwrap();

    let mut collected = Vec::new();
    let mut non_binary = Vec::new();
    let found = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while let Some(msg) = ws.next().await {
            let msg = msg.unwrap();
            if msg.is_binary() {
                collected.extend_from_slice(&msg.into_data());
                if collected
                    .windows(5)
                    .any(|w| w == [0xFF, 0xFE, b'e', b'n', b'd'])
                {
                    return true;
                }
            } else {
                non_binary.push(format!("{msg:?}"));
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    let session = manager.session(&id);
    assert!(
        found,
        "pty bytes were not delivered verbatim as binary frames; \
         binary={collected:?} other={non_binary:?} \
         session_registered={} exited={:?}",
        session.is_some(),
        session.map(|s| s.exited()),
    );
    manager.close(&id).await.unwrap();
}

#[tokio::test]
async fn agent_routes_require_session_header_and_audit_agent() {
    let dir = tempfile::tempdir().unwrap();
    let (state, inv, _jobs) = services(dir.path()).await;
    state.registry.register(Arc::new(AdminOnly));
    let app = remotease_web::router(state);

    // The session header is mandatory — an un-attributed agent call has
    // no audit identity, so the route refuses rather than guessing.
    for (method, uri) in [
        ("GET", "/api/agent/capabilities"),
        ("POST", "/api/agent/cap/echo"),
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"input":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "{method} {uri} without the agent session header must be rejected"
        );
    }

    // A caller-chosen id is refused — only ids the server mints count.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/agent/capabilities")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header("x-remotease-agent-session", "sess-forged")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // Register: the server issues the agent session id.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/session")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let session_id = body_json(res).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // With the issued id: the agent-visible listing mirrors the MCP tool
    // set — `human_only` capabilities stay hidden.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/agent/capabilities")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header("x-remotease-agent-session", &session_id)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    let names: Vec<&str> = body
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["name"].as_str())
        .collect();
    assert_eq!(names, vec!["echo"], "agent list: {names:?}");

    // The invoke lands in serve's registry as Actor::Agent — audit
    // attributes it to the session, identical to an MCP tool call.
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/cap/echo")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header("x-remotease-agent-session", &session_id)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"input":{"x":1}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await, json!({"x": 1}));

    let (actor, outcome): (String, String) =
        sqlx::query_as("SELECT actor, outcome FROM audit ORDER BY id DESC LIMIT 1")
            .fetch_one(inv.pool())
            .await
            .unwrap();
    assert_eq!(actor, format!("agent:{session_id}"));
    assert_eq!(outcome, "ok");
}

#[tokio::test]
async fn shell_ws_flushes_buffered_output_before_close_on_exited_session() {
    // A fast-exiting CLI's final output is still deliverable on the
    // session's broadcast channel when its `/ws/shells/{id}` bridge
    // attaches — the bridge must forward it before closing, not discard
    // it with an immediate Close.
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let manager = state
        .shells
        .clone()
        .expect("services wires a shell manager");
    let app = remotease_web::router(state);

    #[cfg(unix)]
    // /bin/true is absent on some runners (macOS 26 image), so go through
    // the shell, which exists on every unix.
    let (program, args) = (
        Path::new("/bin/sh"),
        vec!["-c".to_string(), "exit 0".to_string()],
    );
    #[cfg(not(unix))]
    let (program, args) = (Path::new("cmd"), vec!["/c".to_string(), "exit".to_string()]);
    let session =
        Arc::new(remotease_shell::PtySession::spawn(program, &args, dir.path(), &[]).unwrap());
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while !session.exited() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("session never exited");
    let id = ShellId("exited-session".to_string());
    manager.insert_session(id.clone(), Arc::clone(&session));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/shells/{}?token={TOKEN}", id.0))
            .await
            .unwrap();

    // Emitted while the bridge drains — models tail output the PTY reader
    // put on the channel around the child's exit. Repeated sends cover the
    // instant before the bridge's receiver subscribes.
    let emitter = tokio::spawn({
        let session = Arc::clone(&session);
        async move {
            for _ in 0..50 {
                session.emit(remotease_shell::PtyEvent::Output(
                    b"final-bytes-42\n".to_vec(),
                ));
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
    });

    let mut saw_output = false;
    let mut saw_close = false;
    for _ in 0..200 {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next())
            .await
            .expect("timed out waiting for ws frames");
        match msg {
            Some(Ok(m)) if m.is_binary() => {
                let data = m.into_data();
                if data
                    .windows(b"final-bytes-42".len())
                    .any(|w| w == b"final-bytes-42")
                {
                    saw_output = true;
                    break;
                }
            }
            Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => break,
            Some(Ok(_)) | Some(Err(_)) => continue,
        }
    }
    emitter.abort();

    // Once the channel goes quiet the bridge closes cleanly.
    if saw_output {
        for _ in 0..200 {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next())
                .await
                .expect("timed out waiting for ws close");
            match msg {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => {
                    saw_close = true;
                    break;
                }
                Some(Ok(_)) | Some(Err(_)) => continue,
            }
        }
    }
    assert!(
        saw_output,
        "buffered pty output was dropped instead of forwarded before Close"
    );
    assert!(
        saw_close,
        "bridge never closed the ws for an exited session"
    );
}

#[tokio::test]
async fn job_result_route_serves_persisted_output() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let id = jobs
        .submit(
            Arc::new(GreeterJob),
            JobMeta {
                capability: "test.greet".to_string(),
                input_hash: "0".repeat(64),
                actor: Actor::Human,
                requires_approval: false,
            },
        )
        .await
        .unwrap();
    for _ in 0..50 {
        if matches!(
            jobs.get(id).await.unwrap().state,
            remotease_jobs::JobState::Done
        ) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/jobs/{}/result", id.0))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_json(res).await["result"], json!({"greeted": true}));

    // Missing job → 404, not a bare null.
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/jobs/9999/result")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

/// The PWA surface: `/manifest.webmanifest` and `/sw.js` are plain static
/// files from `ui/dist` (the UI build drops them there from `ui/public`),
/// served unauthenticated like the rest of the SPA — but `sw.js` must
/// always revalidate, or a stale worker pins the app-shell cache.
#[tokio::test]
async fn pwa_assets_serve_with_sw_js_uncached() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    // Debug builds read `ui/dist` live (gitignored; build.rs seeds a
    // placeholder index.html), so stage the files the UI build emits.
    let dist = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("ui")
        .join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    let staged = ["sw.js", "manifest.webmanifest"];
    for name in staged {
        std::fs::write(dist.join(name), format!("// staged {name}")).unwrap();
    }

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sw.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/javascript"
    );
    assert_eq!(
        res.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-cache"
    );

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/manifest.webmanifest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/manifest+json"
    );

    // Regular assets get no revalidation override.
    let res = app
        .oneshot(
            Request::builder()
                .uri("/index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers().get(header::CACHE_CONTROL).is_none());

    for name in staged {
        let _ = std::fs::remove_file(dist.join(name));
    }
}

/// `operator: true` is local-agent-only: a remote target or a plain shell
/// is a 400 `invalid_input`, never a silent downgrade to a normal shell.
#[tokio::test]
async fn operator_shell_rejects_remote_targets_and_plain_shells() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    for body in [
        r#"{"cli":"claude","operator":true,"vps_id":1}"#,
        r#"{"cli":"sh","operator":true}"#,
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/shells")
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body_json(res).await["code"], "invalid_input", "{body}");
    }
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let body = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn shells_list_reports_cwd_and_history_and_history_routes_work() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let body = format!(r#"{{"cli":"sh","cwd":{}}}"#, json!(work.path()));
    let (st, opened) = call(&app, "POST", "/api/shells", Some(&body)).await;
    assert_eq!(st, StatusCode::OK, "{opened}");
    let id = opened["id"].as_str().unwrap().to_string();

    let (_, listed) = call(&app, "GET", "/api/shells", None).await;
    let row = &listed["shells"][0];
    assert_eq!(row["cwd"], json!(work.path()));
    assert_eq!(row["operator"], false);
    assert!(row["seq"].as_u64().unwrap() > 0);
    let hid = row["history_id"].as_i64().unwrap();

    let (st, hist) = call(&app, "GET", "/api/shells/history", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hist["sessions"][0]["id"], hid);
    assert_eq!(hist["sessions"][0]["live_shell_id"], id);

    let (st, _) = call(
        &app,
        "PATCH",
        &format!("/api/shells/history/{hid}"),
        Some(r#"{"name":"my proj"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (_, hist) = call(&app, "GET", "/api/shells/history", None).await;
    assert_eq!(hist["sessions"][0]["name"], "my proj");
    let (st, _) = call(
        &app,
        "PATCH",
        &format!("/api/shells/history/{hid}"),
        Some(r#"{"name":"  "}"#),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Reopening a row whose shell is still live re-attaches: same id, no
    // second history row.
    let (st, again) = call(
        &app,
        "POST",
        "/api/shells",
        Some(&format!(r#"{{"cli":"sh","history_id":{hid}}}"#)),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(again["id"], id.as_str());

    // After the shell ends, reopen spawns a fresh one in the saved cwd and
    // reuses the same history row.
    call(&app, "DELETE", &format!("/api/shells/{id}"), None).await;
    let (st, fresh) = call(
        &app,
        "POST",
        "/api/shells",
        Some(&format!(r#"{{"cli":"sh","history_id":{hid}}}"#)),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{fresh}");
    assert_ne!(fresh["id"], id.as_str());
    let (_, hist) = call(&app, "GET", "/api/shells/history", None).await;
    assert_eq!(hist["sessions"].as_array().unwrap().len(), 1);

    let fresh_id = fresh["id"].as_str().unwrap().to_string();
    call(&app, "DELETE", &format!("/api/shells/{fresh_id}"), None).await;
    let (st, _) = call(&app, "DELETE", &format!("/api/shells/history/{hid}"), None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(&app, "DELETE", &format!("/api/shells/history/{hid}"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = call(
        &app,
        "POST",
        "/api/shells",
        Some(&format!(r#"{{"cli":"sh","history_id":{hid}}}"#)),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn fs_dirs_lists_only_visible_directories() {
    let dir = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("beta")).unwrap();
    std::fs::create_dir(root.path().join("alpha")).unwrap();
    std::fs::create_dir(root.path().join(".hidden")).unwrap();
    std::fs::write(root.path().join("file.txt"), "x").unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    let uri = format!("/api/fs/dirs?path={}", root.path().display());
    let (st, out) = call(&app, "GET", &uri, None).await;
    assert_eq!(st, StatusCode::OK, "{out}");
    assert_eq!(out["dirs"], json!(["alpha", "beta"]));
    assert!(out["parent"].is_string());
    assert_eq!(
        out["path"],
        json!(std::fs::canonicalize(root.path()).unwrap())
    );

    let (st, _) = call(&app, "GET", "/api/fs/dirs?path=/definitely/not/here", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = call(&app, "GET", &format!("{uri}/file.txt"), None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    // No path → the user's home.
    let (st, out) = call(&app, "GET", "/api/fs/dirs", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(out["path"].is_string());
}

/// `agent_sessions` currently has no eviction or capacity policy —
/// registering a fresh agent session id never fails, so a serve that
/// stays up long enough (or is driven by a misbehaving/compromised
/// bridged subprocess that keeps re-registering) grows this set without
/// bound. Registration past a sane cap must fail predictably (429)
/// instead of growing state forever.
#[tokio::test]
async fn agent_session_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _inv, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    for _ in 0..4096 {
        let (st, _) = call(&app, "POST", "/api/agent/session", None).await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, _) = call(&app, "POST", "/api/agent/session", None).await;
    assert_eq!(
        st,
        StatusCode::TOO_MANY_REQUESTS,
        "registering past the session cap must fail predictably, not grow state forever"
    );
}

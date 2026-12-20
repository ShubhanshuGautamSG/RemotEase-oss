//! Table-driven black-box checks over the whole HTTP surface.
//!
//! One row per route. Every protected row is hit with every credential
//! shape that must fail, with a method it does not serve, and with hostile
//! bodies and path segments; none may answer 5xx, and no response may
//! grant cross-origin access. A guard test parses the router source so a
//! route added without a row here fails the build.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_registry::{
    Capability, CapabilityError, CapabilityFlags, CapabilitySchema, Registry,
};
use remotease_secrets::{SecretStore, SecretString};
use remotease_shell::chat::PageChatManager;
use remotease_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "matrix-session-token";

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
    async fn call(
        &self,
        _ctx: &remotease_registry::CallCtx,
        input: Value,
    ) -> Result<Value, CapabilityError> {
        Ok(input)
    }
}

async fn app(dir: &Path) -> Router {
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
    let mcp = remotease_mcp::McpHttpTransport::new(registry.clone(), inventory.clone());
    let shells = remotease_shell::ShellManager::new(
        registry.clone(),
        inventory.clone(),
        jobs.clone(),
        dir.to_path_buf(),
    )
    .with_mcp_transport(mcp.clone(), "127.0.0.1:18932".parse().unwrap());
    let page_chat = PageChatManager::new(
        inventory.clone(),
        registry.clone(),
        jobs.clone(),
        mcp.clone(),
        "127.0.0.1:18932".parse().unwrap(),
        dir.to_path_buf(),
    );
    #[cfg(target_os = "linux")]
    let page_chat = page_chat.with_sandbox_launcher(install_fake_sandbox(dir));
    remotease_web::router(
        AppState::new(registry, jobs, TOKEN.to_string())
            .with_shells(shells)
            .with_page_chat(page_chat)
            .with_mcp_transport(mcp),
    )
}

#[cfg(target_os = "linux")]
fn install_fake_sandbox(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let launcher = dir.join("test-sandbox-launcher");
    std::fs::write(
        &launcher,
        "#!/bin/sh\n\
         while [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\n\
         [ \"$#\" -gt 0 ] || exit 97\n\
         shift\n\
         exec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    launcher
}

/// `(method, route template exactly as the router spells it, concrete path)`.
/// `/api`-nested routes are written with the prefix; the guard strips it.
const PROTECTED: &[(&str, &str, &str)] = &[
    ("GET", "/api/capabilities", "/api/capabilities"),
    ("POST", "/api/cap/{name}", "/api/cap/echo"),
    ("POST", "/api/agent/session", "/api/agent/session"),
    ("GET", "/api/agent/capabilities", "/api/agent/capabilities"),
    ("POST", "/api/agent/cap/{name}", "/api/agent/cap/echo"),
    ("GET", "/api/plugins", "/api/plugins"),
    ("GET", "/api/setup/host", "/api/setup/host"),
    ("GET", "/api/ai-chat/{page}", "/api/ai-chat/inventory"),
    (
        "POST",
        "/api/ai-chat/{page}/messages",
        "/api/ai-chat/fleet/messages",
    ),
    (
        "POST",
        "/api/ai-chat/{page}/messages/{turn_id}/retry",
        "/api/ai-chat/fleet/messages/turn-one/retry",
    ),
    (
        "DELETE",
        "/api/ai-chat/{page}/generation",
        "/api/ai-chat/fleet/generation",
    ),
    ("POST", "/api/ws-ticket", "/api/ws-ticket"),
    ("GET", "/api/jobs", "/api/jobs"),
    ("GET", "/api/jobs/{id}", "/api/jobs/1"),
    ("GET", "/api/jobs/{id}/result", "/api/jobs/1/result"),
    ("GET", "/api/jobs/{id}/log", "/api/jobs/1/log"),
    ("POST", "/api/jobs/{id}/approve", "/api/jobs/1/approve"),
    ("POST", "/api/jobs/{id}/cancel", "/api/jobs/1/cancel"),
    ("POST", "/api/shells", "/api/shells"),
    ("GET", "/api/shells", "/api/shells"),
    ("GET", "/api/shells/history", "/api/shells/history"),
    ("DELETE", "/api/shells/{id}", "/api/shells/nope"),
    ("PATCH", "/api/shells/history/{id}", "/api/shells/history/1"),
    (
        "DELETE",
        "/api/shells/history/{id}",
        "/api/shells/history/1",
    ),
    ("GET", "/api/fs/dirs", "/api/fs/dirs"),
    ("POST", "/api/backup", "/api/backup"),
    ("POST", "/api/token/rotate", "/api/token/rotate"),
    ("GET", "/api/passkeys", "/api/passkeys"),
    (
        "POST",
        "/api/passkeys/register/options",
        "/api/passkeys/register/options",
    ),
    ("POST", "/api/passkeys/register", "/api/passkeys/register"),
    (
        "POST",
        "/api/passkeys/assert/options",
        "/api/passkeys/assert/options",
    ),
    (
        "POST",
        "/api/passkeys/{id}/remove",
        "/api/passkeys/nope/remove",
    ),
    ("GET", "/ws/jobs/{id}", "/ws/jobs/1"),
    ("GET", "/ws/shells/{id}", "/ws/shells/nope"),
    ("GET", "/ws/localvm/{name}/vnc", "/ws/localvm/nope/vnc"),
];

/// Routes with no bearer middleware, by design.
const PUBLIC: &[(&str, &str)] = &[
    ("GET", "/api/health"),
    ("GET", "/api/version"),
    ("ANY", "/mcp/{token}"),
];

fn is_ws(path: &str) -> bool {
    path.starts_with("/ws/")
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    auth: Option<&str>,
    ctype: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut req = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path);
    if let Some(a) = auth {
        req = req.header(header::AUTHORIZATION, a);
    }
    if let Some(c) = ctype {
        req = req.header(header::CONTENT_TYPE, c);
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let (parts, body) = res.into_parts();
    let bytes = axum::body::to_bytes(body, 8 << 20).await.unwrap();
    (parts.status, parts.headers, bytes.to_vec())
}

fn bearer() -> String {
    format!("Bearer {TOKEN}")
}

/// A route added to `router()` without a row above fails here.
#[test]
fn every_router_path_has_a_matrix_row() {
    let src = include_str!("../src/lib.rs");
    let start = src.find("pub fn router(").expect("router fn");
    let end = src[start..]
        .find(".with_state(state)")
        .map(|i| start + i)
        .expect("end of router");
    let body = &src[start..end];

    // Every string literal that looks like a route path.
    let mut literals = Vec::new();
    let mut rest = body;
    while let Some(i) = rest.find('"') {
        let after = &rest[i + 1..];
        let Some(j) = after.find('"') else { break };
        let lit = &after[..j];
        // `/api` and `/api/` are the nest prefix's 404s, not routes.
        if lit.starts_with('/') && !lit.contains(' ') && lit != "/api" && lit != "/api/" {
            literals.push(lit.to_string());
        }
        rest = &after[j + 1..];
    }
    assert!(literals.len() >= 25, "parsed too few routes: {literals:?}");

    for lit in literals {
        let known = PROTECTED
            .iter()
            .any(|(_, t, _)| *t == lit || *t == format!("/api{lit}"))
            || PUBLIC.iter().any(|(_, t)| *t == lit);
        assert!(
            known,
            "route {lit} is served but has no row in route_matrix.rs"
        );
    }
}

#[tokio::test]
async fn protected_routes_refuse_every_bad_credential_shape() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    let bad: Vec<Option<String>> = vec![
        None,
        Some(String::new()),
        Some("Bearer ".into()),
        Some("Bearer".into()),
        Some("Bearer wrong".into()),
        Some(format!("Bearer {TOKEN}x")),
        Some(format!("Bearer {}", &TOKEN[..TOKEN.len() - 1])),
        Some(format!("Bearer  {TOKEN}")),
        Some(format!("Bearer {TOKEN} ")),
        Some(format!("bearer {TOKEN}")),
        Some(format!("BEARER {TOKEN}")),
        Some(format!("Basic {TOKEN}")),
        Some(format!("Token {TOKEN}")),
        Some(TOKEN.to_string()),
        Some(format!("Bearer {}", TOKEN.to_uppercase())),
    ];
    for (method, _, path) in PROTECTED {
        for auth in &bad {
            let (status, _, _) = send(
                &app,
                method,
                path,
                auth.as_deref(),
                Some("application/json"),
                b"{}".to_vec(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{method} {path} with Authorization {auth:?}"
            );
        }
        // The token in the query string never authenticates plain HTTP
        // routes (only the documented, deprecated WebSocket upgrade path).
        if !is_ws(path) {
            let (status, _, _) = send(
                &app,
                method,
                &format!("{path}?token={TOKEN}"),
                None,
                None,
                vec![],
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}?token=");
        }
    }
}

#[tokio::test]
async fn ws_routes_with_a_bad_ticket_or_no_upgrade_never_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    for (_, _, path) in PROTECTED.iter().filter(|(_, _, p)| is_ws(p)) {
        for q in ["", "?ticket=", "?ticket=bogus", "?token=", "?token=nope"] {
            let (status, _, _) = send(&app, "GET", &format!("{path}{q}"), None, None, vec![]).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}{q}");
        }
        // Authenticated but not an upgrade request: a client error, not 200
        // and not a server error.
        let (status, _, _) = send(&app, "GET", path, Some(&bearer()), None, vec![]).await;
        assert!(
            status.is_client_error(),
            "{path} without upgrade headers gave {status}"
        );
    }
}

#[tokio::test]
async fn wrong_methods_are_405_not_a_fallthrough_to_the_ui() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    for (_, _, path) in PROTECTED {
        let (status, _, body) = send(&app, "TRACE", path, Some(&bearer()), None, vec![]).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "TRACE {path}");
        assert!(
            !String::from_utf8_lossy(&body).contains("<html"),
            "TRACE {path} fell through to the SPA"
        );
    }
    for (method, path) in [("POST", "/api/health"), ("DELETE", "/api/version")] {
        let (status, _, _) = send(&app, method, path, None, None, vec![]).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
    }
}

#[tokio::test]
async fn public_routes_answer_without_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    let (status, _, body) = send(&app, "GET", "/api/health", None, None, vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        serde_json::from_slice::<Value>(&body).is_ok(),
        "health is JSON"
    );
    let (status, _, body) = send(&app, "GET", "/api/version", None, None, vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        serde_json::from_slice::<Value>(&body).is_ok(),
        "version is JSON"
    );
}

#[tokio::test]
async fn an_unknown_mcp_token_is_404_for_every_verb_and_never_the_ui() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    for method in ["GET", "POST", "DELETE", "PUT"] {
        for token in ["nope", "0", "%00", "a".repeat(512).as_str()] {
            let (status, _, body) = send(
                &app,
                method,
                &format!("/mcp/{token}"),
                None,
                Some("application/json"),
                b"{}".to_vec(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} /mcp/{token}");
            assert!(!String::from_utf8_lossy(&body).contains("<html"));
        }
    }
}

/// An API typo must be a JSON 404, not the SPA's index.html with a 200
/// that a script would happily parse as success.
#[tokio::test]
async fn unknown_api_paths_are_json_404_not_the_ui() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    for (method, path) in [
        ("GET", "/api/nope"),
        ("POST", "/api/nope"),
        ("GET", "/api/jobs/1/nope"),
        ("GET", "/api/"),
        ("GET", "/api"),
        ("POST", "/api/cap"),
    ] {
        for auth in [None, Some(bearer())] {
            let (status, headers, body) =
                send(&app, method, path, auth.as_deref(), None, vec![]).await;
            assert!(
                status == StatusCode::NOT_FOUND || status == StatusCode::UNAUTHORIZED,
                "{method} {path} (auth: {}) gave {status}",
                auth.is_some()
            );
            assert!(
                !String::from_utf8_lossy(&body).contains("<html"),
                "{method} {path} returned HTML"
            );
            let _ = headers;
        }
    }
}

#[tokio::test]
async fn hostile_bodies_never_cause_a_server_error() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    let deep = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
    let bodies: Vec<Vec<u8>> = vec![
        vec![],
        b"{".to_vec(),
        b"null".to_vec(),
        b"[]".to_vec(),
        b"\"x\"".to_vec(),
        b"{\"a\":".to_vec(),
        b"1e999999".to_vec(),
        vec![0xff, 0xfe, 0x00, 0xc3, 0x28],
        deep.into_bytes(),
        b"{\"input\":{\"a\":[1,2,3]},\"name\":\"\\u0000\"}".to_vec(),
    ];
    for (method, _, path) in PROTECTED
        .iter()
        .filter(|(m, _, p)| *m == "POST" && !is_ws(p))
    {
        // Rotating the token mid-run would lock the rest of the loop out;
        // its own behaviour is covered in token_rotate.rs.
        if *path == "/api/token/rotate" {
            continue;
        }
        for body in &bodies {
            for ctype in [Some("application/json"), Some("text/plain"), None] {
                let (status, _, _) =
                    send(&app, method, path, Some(&bearer()), ctype, body.clone()).await;
                // 501 is the documented "not configured" answer (e.g. no
                // backup provider in this rig), not a crash.
                // Chat routes answer 503 `claude_unavailable` when the Claude
                // CLI is not installed/logged in, as on CI; that is a
                // documented refusal, not a crash.
                let claude_unavailable =
                    status == StatusCode::SERVICE_UNAVAILABLE && path.starts_with("/api/ai-chat/");
                assert!(
                    !status.is_server_error()
                        || status == StatusCode::NOT_IMPLEMENTED
                        || claude_unavailable,
                    "{method} {path} ({ctype:?}, {} bytes) gave {status}",
                    body.len()
                );
            }
        }
    }
}

#[tokio::test]
async fn hostile_path_segments_never_cause_a_server_error() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    let ids = [
        "abc",
        "-1",
        "0",
        "99999999999999999999999",
        "1.5",
        "%00",
        "%2e%2e",
        "..",
        "%ff",
        "1%2F2",
        "ünï",
    ];
    for id in ids {
        for (method, path) in [
            ("GET", format!("/api/jobs/{id}")),
            ("GET", format!("/api/jobs/{id}/result")),
            ("GET", format!("/api/jobs/{id}/log")),
            ("POST", format!("/api/jobs/{id}/approve")),
            ("POST", format!("/api/jobs/{id}/cancel")),
            ("DELETE", format!("/api/shells/{id}")),
            ("POST", format!("/api/cap/{id}")),
            ("POST", format!("/api/agent/cap/{id}")),
            ("POST", format!("/api/passkeys/{id}/remove")),
        ] {
            let (status, _, _) = send(
                &app,
                method,
                &path,
                Some(&bearer()),
                Some("application/json"),
                b"{}".to_vec(),
            )
            .await;
            assert!(!status.is_server_error(), "{method} {path} gave {status}");
        }
    }
}

/// The UI is same-origin. If any route ever answers a cross-origin
/// preflight or sets an allow-origin header, a hostile page open in the
/// same browser could drive the API with a stolen token.
#[tokio::test]
async fn no_response_grants_cross_origin_access() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    let mut paths: Vec<&str> = PROTECTED.iter().map(|(_, _, p)| *p).collect();
    paths.extend(["/api/health", "/api/version", "/", "/index.html"]);
    for path in paths {
        for method in ["GET", "OPTIONS"] {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .header(header::ORIGIN, "https://evil.example")
                .header("access-control-request-method", "POST")
                .header(header::AUTHORIZATION, bearer())
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert!(
                res.headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none(),
                "{method} {path} granted CORS"
            );
            assert!(!res.status().is_server_error(), "{method} {path}");
        }
    }
}

#[tokio::test]
async fn every_response_carries_the_hardening_headers() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    for (method, path) in [
        ("GET", "/api/health"),
        ("GET", "/api/capabilities"), // 401
        ("GET", "/api/nope"),         // 404
        ("PATCH", "/api/jobs"),       // 405
        ("GET", "/"),
    ] {
        let (_, headers, _) = send(&app, method, path, None, None, vec![]).await;
        for h in ["content-security-policy", "x-content-type-options"] {
            assert!(headers.contains_key(h), "{method} {path} is missing {h}");
        }
    }
}

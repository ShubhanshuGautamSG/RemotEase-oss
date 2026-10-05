//! Streamable-HTTP transport: a remote shell's MCP calls reach the
//! platform over the ssh `-R` forward and must attribute every capability
//! invoke to `Actor::Agent(<shell session id>)` — the shell's own id, not
//! a fresh server-generated one. The token is the only credential the box
//! holds: unknown or revoked tokens never reach a `McpServer`.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use remotease_inventory::Inventory;
use remotease_mcp::{McpHttpTransport, McpTokens};
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, NoopJobs, Registry,
};
use remotease_secrets::{SecretKind, SecretStore, SecretString};
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransport;
use serde_json::{Value, json};
use tower::Service;

struct Echo;

#[async_trait]
impl Capability for Echo {
    fn name(&self) -> &'static str {
        "echo"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "x": true },
                "required": ["x"]
            }),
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

async fn services(dir: &Path) -> (Registry, Inventory) {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let dir = dir.to_path_buf();
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    // Store is opened so the registry's CallCtx matches production wiring.
    let _ = secrets.put(SecretKind::Token, b"unused-in-these-tests");
    let registry = Registry::new(inventory.clone(), Arc::new(secrets), Arc::new(NoopJobs));
    (registry, inventory)
}

/// Mirror of the remotease-web mount: resolve the `{token}` path segment
/// through the transport — unknown or revoked tokens 404 before any
/// `McpServer` sees the request.
async fn mcp_handler(
    State(transport): State<McpHttpTransport>,
    AxumPath(token): AxumPath<String>,
    req: Request,
) -> Response {
    let Some(mut service) = transport.service(&token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    service
        .call(req)
        .await
        .unwrap_or_else(|e| match e {})
        .map(axum::body::Body::new)
}

/// Serve the transport on a loopback port. Returns the base URL (without
/// the `/mcp/{token}` suffix) and the server task.
async fn serve(transport: McpHttpTransport) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let app = axum::Router::new()
        .route("/mcp/{token}", post(mcp_handler))
        .with_state(transport);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, task)
}

#[test]
fn tokens_mint_resolve_revoke() {
    let tokens = McpTokens::new();
    let token = tokens.mint("shell-1");

    // A 128-bit random id, hex-encoded.
    assert_eq!(token.len(), 32, "token: {token}");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(token, tokens.mint("shell-2"), "tokens must be unique");

    assert_eq!(tokens.resolve(&token).as_deref(), Some("shell-1"));
    assert_eq!(tokens.resolve("deadbeef".repeat(4).as_str()), None);

    assert!(tokens.revoke(&token));
    assert_eq!(tokens.resolve(&token), None);
    assert!(!tokens.revoke(&token), "double revoke reports false");
}

#[test]
fn tokens_remint_replaces_old_token() {
    let tokens = McpTokens::new();
    let first = tokens.mint("shell-1");
    let second = tokens.mint("shell-1");
    assert_ne!(first, second);
    assert_eq!(tokens.resolve(&first), None, "stale token must be dead");
    assert_eq!(tokens.resolve(&second).as_deref(), Some("shell-1"));
}

#[tokio::test]
async fn http_round_trip_attributes_calls_to_the_shell_session() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    reg.register(Arc::new(Echo));

    let transport = McpHttpTransport::new(reg, inv.clone());
    let token = transport.mint("shell-42");
    let (addr, server_task) = serve(transport.clone()).await;

    let client = ()
        .serve(StreamableHttpClientTransport::from_uri(format!(
            "http://{addr}/mcp/{token}"
        )))
        .await
        .unwrap();

    let tools = client.list_all_tools().await.unwrap();
    assert!(
        tools.iter().any(|t| t.name == "echo"),
        "tools: {:?}",
        tools.iter().map(|t| t.name.as_ref()).collect::<Vec<_>>()
    );

    let mut arguments = serde_json::Map::new();
    arguments.insert("x".to_string(), json!(7));
    let result = client
        .call_tool(CallToolRequestParams::new("echo").with_arguments(arguments))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false), "result: {result:?}");
    assert_eq!(result.structured_content, Some(json!({"x": 7})));

    // Audit attributes the call to the shell's own agent id — the token
    // resolved to `shell-42`, not a server-generated session id.
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT actor, capability, outcome FROM audit ORDER BY id")
            .fetch_all(inv.pool())
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![(
            "agent:shell-42".to_string(),
            "echo".to_string(),
            "ok".to_string()
        )]
    );

    client.cancel().await.unwrap();
    server_task.abort();
}

/// A capability that blocks until `gate` fires, then flags `called` —
/// stands in for a long capability call the shell's revoke must abort.
struct Blocked {
    called: Arc<std::sync::atomic::AtomicBool>,
    gate: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Capability for Blocked {
    fn name(&self) -> &'static str {
        "blocked"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({ "type": "object" }),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        self.called.store(true, std::sync::atomic::Ordering::SeqCst);
        self.gate.notified().await;
        Ok(json!({ "released": true }))
    }
}

#[tokio::test]
async fn revoked_token_cancels_in_flight_tool_calls() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    reg.register(Arc::new(Blocked {
        called: called.clone(),
        gate: gate.clone(),
    }));

    let transport = McpHttpTransport::new(reg, inv.clone());
    let token = transport.mint("shell-7");
    let (addr, server_task) = serve(transport.clone()).await;

    let client = ()
        .serve(StreamableHttpClientTransport::from_uri(format!(
            "http://{addr}/mcp/{token}"
        )))
        .await
        .unwrap();

    // Start the call, wait until the capability is actually running…
    let call = tokio::spawn(async move {
        client
            .call_tool(CallToolRequestParams::new("blocked"))
            .await
    });
    for _ in 0..500 {
        if called.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        called.load(std::sync::atomic::Ordering::SeqCst),
        "capability never started"
    );

    // …then kill the shell's token: the in-flight call must come back
    // cancelled, not hang on `blocked`'s never-firing gate.
    assert!(transport.revoke(&token));
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), call)
        .await
        .expect("revoked call hung")
        .expect("call task panicked");
    assert!(
        result.is_err(),
        "a revoked token's in-flight call must not succeed: {result:?}"
    );

    server_task.abort();
}

#[tokio::test]
async fn http_unknown_and_revoked_tokens_never_reach_a_server() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    reg.register(Arc::new(Echo));

    let transport = McpHttpTransport::new(reg, inv.clone());
    let token = transport.mint("shell-1");
    let (addr, server_task) = serve(transport.clone()).await;

    // Unknown token: the request never becomes an MCP session.
    let client = reqwest::Client::new();
    let res = client
        .post(format!("http://{addr}/mcp/{}", "f".repeat(32)))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // The minted token works…
    assert!(transport.service(&token).is_some());
    // …until revoked; then the same URL 404s.
    assert!(transport.revoke(&token));
    assert_eq!(transport.resolve(&token), None);
    let res = client
        .post(format!("http://{addr}/mcp/{token}"))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // The revoked token produced no audit rows.
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM audit")
        .fetch_one(inv.pool())
        .await
        .unwrap();
    assert_eq!(count.0, 0);

    server_task.abort();
}

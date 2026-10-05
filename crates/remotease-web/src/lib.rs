//! Web surface: the axum HTTP/WS API every human-driven call goes through.
//!
//! Every `/api/*` route (except `/api/health`) and every `/ws/*` upgrade
//! requires `Authorization: Bearer <session_token>` — the browser cannot set
//! headers on `new WebSocket`, so WS routes also accept the token as a
//! `Sec-WebSocket-Protocol` value (what the UI sends, keeping it out of the
//! URL) or a `?token=` query param for non-browser clients. Calls under
//! `/api/cap/*` are attributed to [`Actor::Human`]: the
//! token IS the human session. Calls under `/api/agent/*` are attributed to
//! [`Actor::Agent`] — their session id comes from `POST /api/agent/session`,
//! never from a caller-chosen header, so an agent identity cannot be forged.
//!
//! `POST /mcp/{token}` sits outside the bearer surface: it is the remote
//! agent shell's MCP bridge, reached from the box through the shell's ssh
//! `-R` forward to this same listener. The session-scoped MCP token in the
//! path is the only credential — the box never holds the platform bearer —
//! and unknown or revoked tokens 404 before any MCP session is built.
//!
//! The SPA is embedded from `ui/dist` via `rust-embed`; when
//! `REMOTEASE_UI_DEV` names a Vite dev-server URL, non-API GETs redirect to
//! it instead (Vite proxies `/api` and `/ws` back to this server).
//!
//! This crate does not enable `remotease-secrets`' `resolver` feature —
//! responses carry opaque refs, never material.

mod routes;
mod ws;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::routing::get;
use remotease_jobs::Jobs;
use remotease_mcp::McpHttpTransport;
use remotease_registry::Registry;
use remotease_shell::ShellManager;

/// One loaded plugin's manifest metadata, served by `GET /api/plugins`.
/// The web crate owns the wire shape; the loader in `remotease-core`
/// fills it from each plugin's `PluginManifest`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    /// Capability names the plugin provides.
    pub capabilities: Vec<String>,
}

/// Services shared by every handler. Cheap to clone — `Registry` and `Jobs`
/// are `Arc`-backed handles.
#[derive(Clone)]
pub struct AppState {
    pub registry: Registry,
    pub jobs: Jobs,
    /// Agent shell manager backing `POST /api/shells` and `/ws/shells/{id}`;
    /// `None` on surfaces that never serve shells (the routes then 503).
    pub shells: Option<ShellManager>,
    /// The transport behind `POST /mcp/{token}` — resolves each remote
    /// shell's session-scoped token to its per-shell MCP service. `None`
    /// when no transport was attached; the route then 404s every token,
    /// which is correct because nothing could have minted one.
    pub mcp_transport: Option<McpHttpTransport>,
    /// Manifests of the plugins loaded at boot, for `GET /api/plugins`.
    pub plugins: Arc<Vec<PluginInfo>>,
    /// The bearer token required on every `/api/*` call and WS upgrade.
    pub session_token: Arc<str>,
    /// Dev-mode Vite server URL (`REMOTEASE_UI_DEV`); non-API GETs redirect
    /// there when set so the SPA dev server owns asset serving.
    pub ui_dev_url: Option<Arc<str>>,
    /// Agent session ids this server has issued (one per `remotease mcp`
    /// subprocess registration). `/api/agent/*` only accepts ids present
    /// here — a caller cannot attribute audit rows to an id the server did
    /// not mint. In-memory on purpose: registrations die with the serve,
    /// and a restarted serve means the bridged subprocess re-registers.
    pub agent_sessions: Arc<Mutex<HashSet<String>>>,
}

impl AppState {
    pub fn new(registry: Registry, jobs: Jobs, session_token: String) -> Self {
        Self {
            registry,
            jobs,
            shells: None,
            mcp_transport: None,
            plugins: Arc::new(Vec::new()),
            session_token: session_token.into(),
            ui_dev_url: std::env::var("REMOTEASE_UI_DEV").ok().map(Into::into),
            agent_sessions: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Attach the agent shell manager so the shell routes serve.
    pub fn with_shells(mut self, shells: ShellManager) -> Self {
        self.shells = Some(shells);
        self
    }

    /// Attach the MCP HTTP transport so `POST /mcp/{token}` serves remote
    /// agent shells. The same handle is shared with whatever mints and
    /// revokes tokens (the shell manager), so a token's lifetime is the
    /// shell's lifetime.
    pub fn with_mcp_transport(mut self, transport: McpHttpTransport) -> Self {
        self.mcp_transport = Some(transport);
        self
    }

    /// Attach the plugin manifests loaded at boot so `GET /api/plugins`
    /// reports them.
    pub fn with_plugins(mut self, plugins: Vec<PluginInfo>) -> Self {
        self.plugins = Arc::new(plugins);
        self
    }
}

/// The full HTTP surface. Bind only to a loopback address — the platform
/// listens on `127.0.0.1` and nothing else.
pub fn router(state: AppState) -> Router {
    // Everything under /api except health, plus all of /ws, sits behind the
    // bearer-token middleware.
    let api = Router::new()
        .route("/capabilities", get(routes::capabilities))
        .route("/cap/{name}", axum::routing::post(routes::invoke))
        .route("/agent/session", axum::routing::post(routes::agent_session))
        .route("/agent/capabilities", get(routes::agent_capabilities))
        .route(
            "/agent/cap/{name}",
            axum::routing::post(routes::agent_invoke),
        )
        .route("/plugins", get(routes::list_plugins))
        .route("/jobs", get(routes::list_jobs))
        .route("/jobs/{id}", get(routes::get_job))
        .route("/jobs/{id}/result", get(routes::job_result))
        .route("/jobs/{id}/log", get(routes::job_log))
        .route(
            "/jobs/{id}/approve",
            axum::routing::post(routes::approve_job),
        )
        .route("/shells", axum::routing::post(routes::open_shell))
        .route("/shells/{id}", axum::routing::delete(routes::close_shell))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            routes::require_token,
        ));

    let sockets = Router::new()
        .route("/ws/jobs/{id}", get(ws::job_events))
        .route("/ws/shells/{id}", get(ws::shell_bridge))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            routes::require_token,
        ));

    Router::new()
        .route("/api/health", get(routes::health))
        // Outside the bearer middleware on purpose: the -R forward from
        // the box reaches this same listener, and the session-scoped MCP
        // token in the path is the only credential the box ever holds.
        // `any`, not just `post`: rmcp's streamable-HTTP session also
        // speaks GET (standalone SSE stream) and DELETE (session
        // termination), and a missed verb must reach the bridge — not
        // fall through to the SPA fallback, which would answer 200 with
        // index.html for revoked or unknown tokens.
        .route("/mcp/{token}", axum::routing::any(routes::mcp_bridge))
        .nest("/api", api)
        .merge(sockets)
        .fallback(routes::static_or_index)
        .with_state(state)
}

/// Bind `bind` and serve until `shutdown` resolves.
pub async fn serve(
    state: AppState,
    bind: SocketAddr,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
}

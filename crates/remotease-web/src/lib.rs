//! Web surface: the axum HTTP/WS API every human-driven call goes through.
//!
//! Every `/api/*` route (except `/api/health`) and every `/ws/*` upgrade
//! requires `Authorization: Bearer <session_token>` — except browser WS
//! upgrades, which cannot carry headers at all. Those authenticate with
//! `?ticket=`: a single-use, 30-second ticket minted by
//! `POST /api/ws-ticket` (bearer-authed) and bound to the minting
//! session, so the session token itself never crosses the WS handshake.
//! `?token=` remains on `/ws/*` as deprecated compat for non-browser
//! clients that cannot mint a ticket. Calls under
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

mod chat;
pub mod passkeys;
mod routes;
pub mod webauthn;
mod ws;

pub use ws::WsTicketStore;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::{delete, get, post};
use remotease_jobs::Jobs;
use remotease_mcp::McpHttpTransport;
use remotease_registry::Registry;
use remotease_shell::ShellManager;
use remotease_shell::chat::PageChatManager;

/// Hard cap on live agent session ids — bounds memory against a serve
/// that stays up long enough, or a misbehaving bridged subprocess that
/// keeps re-registering, to otherwise grow this set forever.
const MAX_AGENT_SESSIONS: usize = 4096;
/// An id unused for this long is stale and reclaimable.
const AGENT_SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Agent session ids this server has issued, each stamped with when it
/// was last seen (minted or matched by an `/api/agent/*` call). Bounded
/// by [`MAX_AGENT_SESSIONS`] and pruned of entries idle past
/// [`AGENT_SESSION_TTL`] on every registration and lookup — registrations
/// die with the serve either way, this just stops the live set from
/// growing without bound while the serve is up.
#[derive(Default)]
pub struct AgentSessions {
    ids: Mutex<HashMap<String, Instant>>,
}

impl AgentSessions {
    fn prune_locked(ids: &mut HashMap<String, Instant>, now: Instant) {
        ids.retain(|_, &mut seen| now.duration_since(seen) < AGENT_SESSION_TTL);
    }

    /// Register a freshly minted id. `Err(())` when the set is at
    /// capacity even after pruning stale entries — the caller should
    /// answer 429 rather than register and grow state forever.
    fn register(&self, id: String) -> Result<(), ()> {
        let now = Instant::now();
        let mut ids = self.ids.lock().expect("agent_sessions lock poisoned");
        Self::prune_locked(&mut ids, now);
        if ids.len() >= MAX_AGENT_SESSIONS {
            return Err(());
        }
        ids.insert(id, now);
        Ok(())
    }

    /// Whether `id` is one this server minted and has not expired.
    /// Refreshes the id's last-seen time on a hit, so an actively used
    /// agent session never expires mid-use.
    fn contains(&self, id: &str) -> bool {
        let now = Instant::now();
        let mut ids = self.ids.lock().expect("agent_sessions lock poisoned");
        Self::prune_locked(&mut ids, now);
        match ids.get_mut(id) {
            Some(seen) => {
                *seen = now;
                true
            }
            None => false,
        }
    }
}

/// Build identity served by `GET /api/version`. The binary stamps the
/// real values from `remotease_core::build_info` at startup; the
/// defaults keep the route meaningful for embedders that never set them.
#[derive(Clone, Debug, serde::Serialize)]
pub struct BuildInfo {
    pub version: String,
    pub git_sha: String,
    pub build_date: String,
}

impl Default for BuildInfo {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            git_sha: "unknown".to_string(),
            build_date: "unknown".to_string(),
        }
    }
}

/// One loaded plugin's manifest metadata, served by `GET /api/plugins`.
/// The web crate owns the wire shape; the loader in `remotease-core`
/// fills it from each plugin's `PluginManifest`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    /// Digest of the `.wasm` bytes the reported manifest came from —
    /// the handle a consent client binds its approval to, so granting
    /// can never silently cover bytes the caller did not review.
    pub wasm_sha256: String,
    /// Capability names the plugin provides.
    pub capabilities: Vec<String>,
    /// Capability names the plugin may reach through `cap_call` — the
    /// reach a human consents to before the plugin activates.
    pub required_caps: Vec<String>,
    /// A consent row matching `(id, current wasm sha256)` exists. Always
    /// false when `required_caps` is empty — nothing needs consent.
    pub consented: bool,
    /// The publisher name a `<name>.wasm.sig` sidecar verified against
    /// the user's trust store — author identity only; it never affects
    /// consent. `None` when the plugin is unsigned or its signature is
    /// invalid.
    pub verified_publisher: Option<String>,
    /// A `.wasm.sig` sidecar exists but cannot be trusted — unparseable,
    /// an untrusted publisher, or a signature that does not verify. The
    /// plugin is denied like a tombstone (never activated) until it is
    /// re-installed or the sidecar removed.
    pub signature_invalid: bool,
    /// The plugin is not permitted to run and needs a fresh consent:
    /// non-empty `required_caps` with no matching grant, or a revoked
    /// tombstone (any plugin class). Manifest-evaluated at most — and
    /// only while its bytes differ from the entry a tombstone covers —
    /// so its capabilities do not exist on the registry.
    pub awaiting_consent: bool,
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
    /// Page-scoped Claude chats. `None` on surfaces that do not configure
    /// local Claude chat; the routes then return 503 without spawning.
    pub page_chat: Option<PageChatManager>,
    /// The transport behind `POST /mcp/{token}` — resolves each remote
    /// shell's session-scoped token to its per-shell MCP service. `None`
    /// when no transport was attached; the route then 404s every token,
    /// which is correct because nothing could have minted one.
    pub mcp_transport: Option<McpHttpTransport>,
    /// Live plugin list behind `GET /api/plugins` — the plugin manager
    /// republishes it on every rescan/consent/revoke so the route
    /// reports current consent state, not a boot-time snapshot.
    pub plugins: Arc<tokio::sync::RwLock<Vec<PluginInfo>>>,
    /// Where plugins are installed, shown on the Plugins page.
    pub plugins_dir: Option<std::path::PathBuf>,
    /// The bearer token required on every `/api/*` call and WS upgrade.
    session_token: Arc<std::sync::RwLock<Arc<str>>>,
    /// Persists a freshly generated session token and returns it
    /// (`POST /api/token/rotate`). `None` → the route answers 501.
    pub token_rotator: Option<TokenRotator>,
    /// Builds a `.tar.gz` backup (never including the master key) for
    /// `POST /api/backup`. `None` → 501.
    pub backup_provider: Option<BackupProvider>,
    /// Dev-mode Vite server URL (`REMOTEASE_UI_DEV`); non-API GETs redirect
    /// there when set so the SPA dev server owns asset serving.
    pub ui_dev_url: Option<Arc<str>>,
    /// Agent session ids this server has issued (one per `remotease mcp`
    /// subprocess registration). `/api/agent/*` only accepts ids present
    /// here — a caller cannot attribute audit rows to an id the server did
    /// not mint. In-memory on purpose: registrations die with the serve,
    /// and a restarted serve means the bridged subprocess re-registers.
    /// Bounded and TTL'd — see [`AgentSessions`].
    pub agent_sessions: Arc<AgentSessions>,
    /// Single-use WS upgrade tickets minted by `POST /api/ws-ticket` and
    /// redeemed by `?ticket=` on `/ws/*` upgrades — how a browser
    /// authenticates a socket without the session token ever crossing
    /// the handshake. In-process: tickets die with the serve.
    pub ws_tickets: Arc<WsTicketStore>,
    /// Build identity `GET /api/version` serves.
    pub build_info: BuildInfo,
    /// RP ID + allowed origins passkeys are bound to.
    pub passkey_config: Arc<passkeys::PasskeyConfig>,
    /// Single-use, purpose-bound WebAuthn challenges (in memory).
    pub passkey_challenges: Arc<passkeys::ChallengeStore>,
}

/// Generates, persists and returns a new session token.
pub type TokenRotator = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

/// Produces the bytes of a backup archive.
pub type BackupProvider = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, String>> + Send>>
        + Send
        + Sync,
>;

impl AppState {
    pub fn with_backup_provider(mut self, p: BackupProvider) -> Self {
        self.backup_provider = Some(p);
        self
    }

    /// The bearer token currently required on `/api/*` and `/ws/*`.
    pub fn session_token(&self) -> Arc<str> {
        self.session_token
            .read()
            .expect("token lock poisoned")
            .clone()
    }

    pub(crate) fn set_session_token(&self, token: &str) {
        *self.session_token.write().expect("token lock poisoned") = token.into();
    }

    pub fn with_token_rotator(mut self, rotator: TokenRotator) -> Self {
        self.token_rotator = Some(rotator);
        self
    }

    pub fn new(registry: Registry, jobs: Jobs, session_token: String) -> Self {
        Self {
            registry,
            jobs,
            shells: None,
            page_chat: None,
            mcp_transport: None,
            plugins: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            plugins_dir: None,
            session_token: Arc::new(std::sync::RwLock::new(session_token.into())),
            token_rotator: None,
            backup_provider: None,
            ui_dev_url: std::env::var("REMOTEASE_UI_DEV").ok().map(Into::into),
            agent_sessions: Arc::new(AgentSessions::default()),
            ws_tickets: Arc::new(WsTicketStore::new()),
            build_info: BuildInfo::default(),
            passkey_config: Arc::new(passkeys::PasskeyConfig::for_port(7480)),
            passkey_challenges: Arc::new(passkeys::ChallengeStore::default()),
        }
    }

    /// Bind passkeys to the port serve actually listens on
    /// (`http://localhost:{port}`).
    pub fn with_passkey_config(mut self, config: passkeys::PasskeyConfig) -> Self {
        self.passkey_config = Arc::new(config);
        self
    }

    /// Attach the build identity `GET /api/version` serves — the binary
    /// passes its `build.rs`-stamped values here.
    pub fn with_build_info(mut self, build_info: BuildInfo) -> Self {
        self.build_info = build_info;
        self
    }

    /// Attach the agent shell manager so the shell routes serve.
    pub fn with_shells(mut self, shells: ShellManager) -> Self {
        self.shells = Some(shells);
        self
    }

    pub fn with_page_chat(mut self, page_chat: PageChatManager) -> Self {
        self.page_chat = Some(page_chat);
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

    /// Record where plugins are installed (shown on the Plugins page).
    pub fn with_plugins_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.plugins_dir = Some(dir);
        self
    }

    /// Attach the live plugin list the manager publishes — the route
    /// reads whatever the manager last wrote, so consent/revoke show
    /// up without a restart.
    pub fn with_plugins(mut self, plugins: Arc<tokio::sync::RwLock<Vec<PluginInfo>>>) -> Self {
        self.plugins = plugins;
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
        .route("/setup/host", get(chat::setup_host))
        .route("/ai-chat/{page}", get(chat::load))
        .route("/ai-chat/{page}/messages", post(chat::send))
        .route(
            "/ai-chat/{page}/messages/{turn_id}/retry",
            post(chat::retry),
        )
        .route("/ai-chat/{page}/generation", delete(chat::stop))
        .route("/ws-ticket", axum::routing::post(routes::ws_ticket))
        .route("/jobs", get(routes::list_jobs))
        .route("/jobs/{id}", get(routes::get_job))
        .route("/jobs/{id}/result", get(routes::job_result))
        .route("/jobs/{id}/log", get(routes::job_log))
        .route(
            "/jobs/{id}/approve",
            axum::routing::post(routes::approve_job),
        )
        .route("/jobs/{id}/cancel", axum::routing::post(routes::cancel_job))
        .route(
            "/shells",
            axum::routing::post(routes::open_shell).get(routes::list_shells),
        )
        .route("/shells/{id}", axum::routing::delete(routes::close_shell))
        .route("/shells/history", get(routes::list_shell_history))
        .route(
            "/shells/history/{id}",
            axum::routing::patch(routes::rename_shell_history).delete(routes::delete_shell_history),
        )
        .route("/fs/dirs", get(routes::fs_dirs))
        .route("/backup", axum::routing::post(routes::download_backup))
        .route("/token/rotate", axum::routing::post(routes::rotate_token))
        .route("/passkeys", get(passkeys::list))
        .route(
            "/passkeys/register/options",
            axum::routing::post(passkeys::register_options),
        )
        .route(
            "/passkeys/register",
            axum::routing::post(passkeys::register),
        )
        .route(
            "/passkeys/assert/options",
            axum::routing::post(passkeys::assert_options),
        )
        .route(
            "/passkeys/{id}/remove",
            axum::routing::post(passkeys::remove),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            routes::require_token,
        ))
        // An unknown API path is a JSON 404, never the SPA's index.html:
        // a typo'd endpoint must not look like a 200 to a script.
        .fallback(routes::api_not_found);

    let sockets = Router::new()
        .route("/ws/jobs/{id}", get(ws::job_events))
        .route("/ws/shells/{id}", get(ws::shell_bridge))
        .route("/ws/localvm/{name}/vnc", get(ws::localvm_vnc))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            routes::require_token,
        ));

    Router::new()
        .route("/api/health", get(routes::health))
        // Public like health: the build identity the UI footer shows.
        .route("/api/version", get(routes::version))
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
        // The nest prefix itself is not covered by the nested fallback.
        .route("/api", axum::routing::any(routes::api_not_found))
        .route("/api/", axum::routing::any(routes::api_not_found))
        .merge(sockets)
        .fallback(routes::static_or_index)
        // Global body cap: no route today legitimately accepts a
        // payload over 1 MiB, so anything larger is refused on its
        // Content-Length before routing, auth, or body buffering.
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            MAX_REQUEST_BODY_BYTES,
        ))
        .layer(axum::middleware::map_response(security_headers))
        .with_state(state)
}

/// Defence in depth for the embedded UI: even though the page is only
/// ever served from loopback, a hostile page in the same browser must not
/// be able to frame it (clickjacking an Approve button), and a stray
/// injection must not be able to load script from elsewhere.
/// `connect-src` allows `ws:`/`wss:` because the terminal and job streams
/// are WebSockets to this same origin; `style-src` keeps `'unsafe-inline'`
/// because the UI sets inline style attributes.
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; \
    style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; \
    connect-src 'self' ws: wss:; worker-src 'self' blob:; manifest-src 'self'; \
    object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

async fn security_headers(mut resp: axum::response::Response) -> axum::response::Response {
    use axum::http::{HeaderValue, header::HeaderName};
    let h = resp.headers_mut();
    for (name, value) in [
        ("content-security-policy", CONTENT_SECURITY_POLICY),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-opener-policy", "same-origin"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
    ] {
        h.entry(HeaderName::from_static(name))
            .or_insert(HeaderValue::from_static(value));
    }
    resp
}

/// Largest accepted request body (1 MiB). Asserted by
/// `tests/body_limit.rs` — a route that ever needs more must lift this
/// deliberately, not silently.
const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

/// How long in-flight requests get to finish after shutdown is requested.
/// Without a cap, one open streaming response (an Ask AI reply in an
/// installed PWA, a WebSocket) keeps the process — and the data directory's
/// secrets lock — alive indefinitely, so a relaunch after the desktop app
/// died could never start.
pub const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Bind `bind` and serve until `shutdown` resolves, then drain in-flight
/// requests for at most [`SHUTDOWN_GRACE`].
pub async fn serve(
    state: AppState,
    bind: SocketAddr,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    serve_listener(listener, router(state), shutdown, SHUTDOWN_GRACE).await
}

async fn serve_listener(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    grace: std::time::Duration,
) -> std::io::Result<()> {
    let (requested_tx, requested_rx) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        shutdown.await;
        let _ = requested_tx.send(());
    });
    tokio::select! {
        result = server => result,
        _ = async {
            // Only counts down once shutdown was actually requested.
            if requested_rx.await.is_ok() {
                tokio::time::sleep(grace).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            tracing::warn!(?grace, "shutdown grace elapsed with requests still open; exiting anyway");
            Ok(())
        }
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    use axum::response::sse::{Event, Sse};
    use axum::routing::get;
    use std::convert::Infallible;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A response that never ends, like an Ask AI stream with a quiet model.
    fn endless_app() -> Router {
        Router::new().route(
            "/stream",
            get(|| async {
                let events = futures_util::stream::pending::<Result<Event, Infallible>>();
                Sse::new(events)
            }),
        )
    }

    #[tokio::test]
    async fn serve_exits_after_grace_even_with_an_open_stream() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_listener(
            listener,
            endless_app(),
            async move {
                let _ = stopped.await;
            },
            Duration::from_millis(300),
        ));

        // Open the stream and wait for its headers so it is truly in flight.
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /stream HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 64];
        let n = client.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));

        let asked = Instant::now();
        stop.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), server).await;
        let elapsed = asked.elapsed();
        assert!(result.is_ok(), "server must exit with a stream still open");
        assert!(
            elapsed >= Duration::from_millis(250),
            "should have waited out the grace period first: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn serve_runs_until_shutdown_is_requested() {
        // The grace timer must not start before shutdown is asked for.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_listener(
            listener,
            endless_app(),
            async move {
                let _ = stopped.await;
            },
            Duration::from_millis(50),
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !server.is_finished(),
            "exited before shutdown was requested"
        );
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("exits after shutdown")
            .unwrap()
            .unwrap();
    }
}

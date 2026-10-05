//! WS ticket auth for `/ws/*`: `POST /api/ws-ticket` mints a single-use,
//! 30-second ticket bound to the caller's session token; a `?ticket=`
//! upgrade redeems it exactly once. The session token itself never
//! crosses the WS handshake — `?token=` remains only as deprecated
//! compat for non-browser clients, and the old token-as-subprotocol
//! path is gone (a ticket or nothing).

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::StreamExt;
use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_registry::{Actor, CallCtx, CapabilityError, JobHandler, JobMeta, JobRun, Registry};
use remotease_secrets::{SecretStore, SecretString};
use remotease_web::{AppState, WsTicketStore};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tower::ServiceExt;

const TOKEN: &str = "test-session-token";

struct GreeterJob;

#[async_trait]
impl JobHandler for GreeterJob {
    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.log("hello from job").await?;
        Ok(json!({"greeted": true}))
    }
}

/// Minimal services for the WS surface: auth happens in the bearer
/// middleware, so neither the shell manager nor the MCP transport is
/// wired here.
async fn services(dir: &Path) -> (AppState, Jobs) {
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
    (
        AppState::new(registry, jobs.clone(), TOKEN.to_string()),
        jobs,
    )
}

async fn serve(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Mint a ticket through the in-process router — minting is a plain
/// bearer-authed POST; only the upgrade needs a real socket.
async fn mint(app: &Router) -> String {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ws-ticket")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["ticket"]
        .as_str()
        .expect("mint response carries a ticket")
        .to_string()
}

/// The WS handshake either upgrades or dies in the bearer middleware —
/// a ticket/token failure surfaces as an HTTP 401, never an upgraded
/// socket.
async fn expect_401(request: impl IntoClientRequest + Unpin) {
    let err = tokio_tungstenite::connect_async(request)
        .await
        .expect_err("upgrade must be rejected");
    let WsError::Http(res) = err else {
        panic!("expected HTTP rejection, got {err:?}");
    };
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

/// First frame off a live socket — the upgrade is what the test cares
/// about, so any well-formed frame (snapshot or the not_found error)
/// proves auth passed.
async fn first_frame<S>(ws: &mut S) -> Value
where
    S: StreamExt<Item = Result<Message, WsError>> + Unpin,
{
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for ws frame")
        .expect("stream ended before first frame")
        .unwrap();
    serde_json::from_str(&msg.into_text().unwrap()).unwrap()
}

#[tokio::test]
async fn ws_ticket_route_requires_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);

    for auth in [None, Some("Bearer wrong")] {
        let mut req = Request::builder().method("POST").uri("/api/ws-ticket");
        if let Some(a) = auth {
            req = req.header(header::AUTHORIZATION, a);
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    // Minted tickets are distinct opaque ids.
    let a = mint(&app).await;
    let b = mint(&app).await;
    assert!(!a.is_empty());
    assert_ne!(a, b);
}

#[tokio::test]
async fn minted_ticket_upgrades_once_then_replay_401s() {
    let dir = tempfile::tempdir().unwrap();
    let (state, jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);
    let addr = serve(app.clone()).await;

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

    // First use upgrades: the job snapshot frame arrives.
    let ticket = mint(&app).await;
    let (mut ws, _res) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/{}?ticket={ticket}", id.0))
            .await
            .unwrap();
    let event = first_frame(&mut ws).await;
    assert_eq!(event["kind"], "snapshot");
    assert_eq!(event["job"]["id"], id.0);
    drop(ws);

    // Replay: a spent ticket 401s — single-use is the whole point.
    expect_401(format!("ws://{addr}/ws/jobs/{}?ticket={ticket}", id.0)).await;
}

#[tokio::test]
async fn expired_ticket_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, _jobs) = services(dir.path()).await;
    // Same contract as the 30s production TTL without the 30s nap.
    state.ws_tickets = Arc::new(WsTicketStore::with_ttl(Duration::from_millis(50)));
    let app = remotease_web::router(state);
    let addr = serve(app.clone()).await;

    let ticket = mint(&app).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    expect_401(format!("ws://{addr}/ws/jobs/1?ticket={ticket}")).await;
}

#[tokio::test]
async fn missing_or_unknown_ticket_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);
    let addr = serve(app).await;

    // No credential at all → 401.
    expect_401(format!("ws://{addr}/ws/jobs/1")).await;
    // A ticket nobody minted → 401.
    expect_401(format!(
        "ws://{addr}/ws/jobs/1?ticket=01JFAKE000000000000000000"
    ))
    .await;
}

#[tokio::test]
async fn token_query_remains_as_deprecated_compat() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);
    let addr = serve(app).await;

    // `?token=` is kept for non-browser clients (documented compat) —
    // it still upgrades even though the UI never sends it anymore.
    let (mut ws, _res) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/1?token={TOKEN}"))
            .await
            .unwrap();
    // No such job — but the upgrade itself is what auth gates.
    let event = first_frame(&mut ws).await;
    assert_eq!(event["kind"], "error");
    assert_eq!(event["code"], "not_found");
    drop(ws);

    expect_401(format!("ws://{addr}/ws/jobs/1?token=wrong")).await;
}

#[tokio::test]
async fn ticket_upgrades_shells_route_too() {
    // The ?ticket= path lives in shared /ws/* middleware, so it must
    // authenticate every ws route — not just /ws/jobs. No shell manager
    // is wired here, so a valid upgrade answers the bridge's not_found
    // frame, and the spent ticket 401s on replay.
    let dir = tempfile::tempdir().unwrap();
    let (state, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);
    let addr = serve(app.clone()).await;

    let ticket = mint(&app).await;
    let (mut ws, _res) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/shells/shell-1?ticket={ticket}"))
            .await
            .unwrap();
    let event = first_frame(&mut ws).await;
    assert_eq!(event["kind"], "error");
    assert_eq!(event["code"], "not_found");
    drop(ws);

    expect_401(format!("ws://{addr}/ws/shells/shell-1?ticket={ticket}")).await;
}

#[tokio::test]
async fn subprotocol_token_no_longer_authenticates() {
    // The old UI handshake offered the session token as a
    // `Sec-WebSocket-Protocol` value. That path is gone: a token in the
    // protocol header is just another offer string, and only the marker
    // negotiates. (The marker stays for future typed channels.)
    let dir = tempfile::tempdir().unwrap();
    let (state, _jobs) = services(dir.path()).await;
    let app = remotease_web::router(state);
    let addr = serve(app.clone()).await;

    let mut req = format!("ws://{addr}/ws/jobs/1")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        header::HeaderValue::from_str(&format!("remotease.bearer, {TOKEN}")).unwrap(),
    );
    expect_401(req).await;

    // Marker alone + a real ticket upgrades and echoes the marker.
    let ticket = mint(&app).await;
    let mut req = format!("ws://{addr}/ws/jobs/1?ticket={ticket}")
        .into_client_request()
        .unwrap();
    req.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        header::HeaderValue::from_static("remotease.bearer"),
    );
    let (_ws, res) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(
        res.headers()
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|v| v.to_str().ok()),
        Some("remotease.bearer")
    );
}

#[test]
fn ticket_store_redeems_once_within_binding() {
    let store = WsTicketStore::with_ttl(Duration::from_secs(30));
    let ticket = store.mint(Arc::from("token-a"));

    // The bind check: a ticket minted for token A must not auth as B
    // (one session token today — the stored binding is the contract).
    assert!(!store.redeem(&ticket, "token-b"));
    // An unknown ticket never redeems.
    assert!(!store.redeem("01JNOPE0000000000000000000", "token-a"));
    // The real redemption works exactly once.
    assert!(store.redeem(&ticket, "token-a"));
    assert!(!store.redeem(&ticket, "token-a"));
}

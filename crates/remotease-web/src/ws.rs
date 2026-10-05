//! WebSocket surface: live `JobEvent` streams for the UI, plus the
//! single-use ticket store that authenticates browser upgrades.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use remotease_jobs::{JobError, JobEvent, JobId};
use remotease_shell::{PtyEvent, ShellId};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;

use crate::AppState;
use crate::routes::JobView;

/// Marker subprotocol the UI offers. The server echoes it so clients
/// that require a negotiated subprotocol still upgrade; the session
/// token no longer rides alongside it — `?ticket=` carries the auth.
const WS_AUTH_PROTOCOL: &str = "remotease.bearer";

/// One minted WS ticket: single-use, TTL-bound, and bound to the session
/// token that minted it — the bind check is the contract that a ticket
/// issued to session A cannot authorize as session B.
struct WsTicket {
    bound_token: Arc<str>,
    expires_at: Instant,
    used: bool,
}

/// In-process store for WS upgrade tickets. `POST /api/ws-ticket` mints
/// one per socket a browser wants to open; `?ticket=` on a `/ws/*`
/// upgrade redeems it exactly once inside the TTL. Tickets die with the
/// process — a restarted serve invalidates them along with the session
/// token, which is the desired coupling.
pub struct WsTicketStore {
    ttl: Duration,
    inner: Mutex<HashMap<String, WsTicket>>,
}

impl WsTicketStore {
    /// Production TTL: long enough for the mint→`new WebSocket` round
    /// trip, short enough that a leaked ticket is worthless in seconds.
    pub const DEFAULT_TTL: Duration = Duration::from_secs(30);

    pub fn new() -> Self {
        Self::with_ttl(Self::DEFAULT_TTL)
    }

    /// Tests exercise the same contract at millisecond TTLs.
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Mint a ticket bound to `session_token`. Expired and spent tickets
    /// are swept here — redemption is the only other touch point, so the
    /// map stays bounded by the socket-open rate.
    pub fn mint(&self, session_token: Arc<str>) -> String {
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("ws ticket store poisoned");
        inner.retain(|_, t| !t.used && t.expires_at > now);
        let id = ulid::Ulid::new().to_string();
        inner.insert(
            id.clone(),
            WsTicket {
                bound_token: session_token,
                expires_at: now + self.ttl,
                used: false,
            },
        );
        id
    }

    /// Redeem a ticket: true exactly once, inside its TTL, and only for
    /// the session token it was minted under.
    pub fn redeem(&self, id: &str, session_token: &str) -> bool {
        let mut inner = self.inner.lock().expect("ws ticket store poisoned");
        match inner.get_mut(id) {
            Some(t)
                if !t.used
                    && t.expires_at > Instant::now()
                    && crate::routes::tokens_equal(
                        t.bound_token.as_bytes(),
                        session_token.as_bytes(),
                    ) =>
            {
                t.used = true;
                true
            }
            _ => false,
        }
    }
}

impl Default for WsTicketStore {
    fn default() -> Self {
        Self::new()
    }
}

/// `GET /ws/jobs/{id}` — upgrade, send the current job row as a snapshot,
/// then stream `JobEvent`s as they are broadcast. Auth happens in the
/// `require_token` middleware before the upgrade.
pub async fn job_events(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.protocols([WS_AUTH_PROTOCOL])
        .on_upgrade(move |socket| stream_job(state, JobId(id), socket))
}

async fn stream_job(state: AppState, id: JobId, socket: WebSocket) {
    // Subscribe before reading the snapshot: events emitted during the
    // snapshot read stay queued on the receiver instead of being lost.
    let mut rx = state.jobs.stream(id);
    let (mut sender, mut receiver) = socket.split();

    let snapshot = match state.jobs.get(id).await {
        Ok(rec) => json!({"kind": "snapshot", "job": JobView::from(rec)}),
        Err(JobError::NotFound(_)) => json!({"kind": "error", "code": "not_found"}),
        Err(e) => json!({"kind": "error", "code": "internal", "message": e.to_string()}),
    };
    if sender
        .send(Message::Text(snapshot.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    if matches!(snapshot["kind"].as_str(), Some("error")) {
        return;
    }

    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(ev) => {
                        let frame = event_json(&ev);
                        if sender
                            .send(Message::Text(frame.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

/// `GET /ws/shells/{id}` — upgrade, then bridge xterm.js ↔ the shell's PTY.
/// Binary frames carry PTY output to the browser verbatim — PTY reads are
/// byte chunks, not chunk-aligned UTF-8, so lossy per-chunk decoding would
/// mangle split multi-byte characters to U+FFFD. Text or binary frames
/// from the browser are written to the PTY as input. Auth happens in the
/// `require_token` middleware before the upgrade.
pub async fn shell_bridge(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.protocols([WS_AUTH_PROTOCOL])
        .on_upgrade(move |socket| bridge_shell(state, ShellId(id), socket))
}

async fn bridge_shell(state: AppState, id: ShellId, socket: WebSocket) {
    let (mut sender, mut receiver) = socket.split();
    let Some(session) = state.shells.as_ref().and_then(|m| m.session(&id)) else {
        let _ = sender
            .send(Message::Text(
                json!({"kind": "error", "code": "not_found"})
                    .to_string()
                    .into(),
            ))
            .await;
        return;
    };
    // History first: output emitted between spawn and this subscribe —
    // a remote shell's startup prompt, which `early_exit`'s settle watch
    // consumed — replays so the terminal never attaches to a blank
    // screen. The snapshot+receiver pair comes out of one lock: each
    // chunk arrives exactly once.
    let (history, mut rx) = session.subscribe_with_history();
    if !history.is_empty() && sender.send(Message::Binary(history.into())).await.is_err() {
        return;
    }
    // The child may already have exited before our subscribe; even then,
    // drain the events it left queued on the channel first — a
    // fast-exiting CLI's final output is still buffered there and must
    // reach this client ahead of Close. The PTY never sends again once
    // Exited fired, so a quiet channel ends the drain.
    if session.exited() {
        while let Ok(event) = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            // Exited and lagged/closed — nothing more worth waiting
            // for past whatever output is still queued.
            if let Ok(PtyEvent::Output(bytes)) = event
                && sender.send(Message::Binary(bytes.into())).await.is_err()
            {
                return;
            }
        }
        let _ = sender.send(Message::Close(None)).await;
        return;
    }
    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(PtyEvent::Output(bytes)) => {
                        if sender.send(Message::Binary(bytes.into())).await.is_err() {
                            break;
                        }
                    }
                    Ok(PtyEvent::Exited) => {
                        let _ = sender.send(Message::Close(None)).await;
                        break;
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Text(t))) => {
                        // A text frame that parses as `{"resize": {"cols": N, "rows": N}}`
                        // is a control message, not keystrokes — everything
                        // else is written to the PTY verbatim.
                        if let Some((cols, rows)) = resize_of(&t) {
                            if session.resize(cols, rows).is_err() {
                                break;
                            }
                        } else if session.write(t.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(b))) => {
                        if session.write(&b).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

/// Parse a client text frame as a resize control message. Only the exact
/// `{"resize": {"cols": N, "rows": N}}` shape is intercepted — a user
/// typing that literal JSON in the terminal is a vanishingly small risk,
/// and sizing keys are u16 so stray objects can't be misread.
fn resize_of(text: &str) -> Option<(u16, u16)> {
    let v: Value = serde_json::from_str(text).ok()?;
    let r = v.get("resize")?;
    let cols = r.get("cols")?.as_u64()?.try_into().ok()?;
    let rows = r.get("rows")?.as_u64()?.try_into().ok()?;
    Some((cols, rows))
}

/// Serialize a [`JobEvent`] for the wire. The enum is internally tagged
/// (`kind`), so this is just `serde_json` — kept as a helper so the send
/// loop stays readable.
fn event_json(ev: &JobEvent) -> Value {
    serde_json::to_value(ev).unwrap_or_else(|_| json!({"kind": "error"}))
}

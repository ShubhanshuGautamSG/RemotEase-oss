//! WebSocket surface: live `JobEvent` streams for the UI.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use remotease_jobs::{JobError, JobEvent, JobId};
use remotease_shell::{PtyEvent, ShellId};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

use crate::AppState;
use crate::routes::JobView;

/// Marker subprotocol the UI offers next to the session token. The server
/// echoes it (never the token) so clients that require a negotiated
/// subprotocol still upgrade.
const WS_AUTH_PROTOCOL: &str = "remotease.bearer";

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

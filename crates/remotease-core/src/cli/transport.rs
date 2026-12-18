//! Command transport: the single decision "is there a serve to talk
//! to?" Once per command. `Bridged` sends capability invocations over
//! serve's loopback API (jobs land in the server's durable runner, the
//! one `jobs`/`dash` watch); `Local` opens the platform in-process so
//! headless hosts without a running serve still work — with a warning
//! whenever the submitted work is a job, because those rows belong to
//! this process only.

use anyhow::Result;
use remotease_core::config::Config;
use remotease_registry::{Actor, CapabilityError};
use serde_json::Value;

use super::client::ApiClient;
use super::out::Out;
use crate::platform::{Platform, open_platform};

pub enum Transport {
    Bridged(ApiClient),
    Local(Platform),
}

/// One event the job watcher renders: a log line, a state transition,
/// or a transport-level error. `kind` mirrors the wire shape:
/// `snapshot`, `log`, `state`.
pub struct JobFrame {
    pub kind: &'static str,
    pub text: String,
    /// For `state` frames — the state name (`done`, `awaiting`, …).
    pub state: Option<String>,
    /// For `snapshot`/`state` frames — checkpoint/error detail.
    pub detail: Option<String>,
}

impl Transport {
    /// Probe `GET /api/health` once; fall back to a local platform. Only
    /// `--local` skips the probe. The local fallback warns because its
    /// jobs live only in this process's runner.
    pub async fn resolve(config: &Config, out: &Out, force_local: bool) -> Result<Self> {
        if !config.bind.ip().is_loopback() && !out.quiet {
            out.warn(format!(
                "configured bind {} is not loopback — refusing to bridge; \
                 check config.bind",
                config.bind
            ));
        }
        if config.bind.ip().is_loopback() && !force_local {
            let client = ApiClient::new(config);
            if client.probe().await {
                return Ok(Transport::Bridged(client));
            }
            out.note(format!(
                "no serve on {} — opening the platform locally",
                config.bind
            ));
        } else if force_local {
            out.note("--local: running against the data dir directly");
        }
        Ok(Transport::Local(open_platform(config).await?))
    }

    /// Force the bridged surface — commands that need the server's PTY
    /// machinery (shell attach) can't run local.
    pub async fn bridged_only(config: &Config, what: &str) -> Result<ApiClient> {
        let client = ApiClient::new(config);
        if client.probe().await {
            Ok(client)
        } else {
            anyhow::bail!(
                "{what} needs a running `remotease serve` on {} — start it \
                 in another terminal and retry",
                config.bind
            )
        }
    }

    /// [`Self::bridged_only`] wrapped as a `Transport` — the registry
    /// commands (`plugins search/outdated/install <id>/update`) stage
    /// server-side jobs by design, so they need the running serve even
    /// though read commands fall back to local.
    pub async fn bridged(config: &Config, what: &str) -> Result<Self> {
        Ok(Transport::Bridged(Self::bridged_only(config, what).await?))
    }

    /// Invoke a capability as `Actor::Human` — the CLI always acts as the
    /// human session; `human_only` caps (consent, keygen) stay reachable.
    pub async fn cap(&self, name: &str, input: Value) -> Result<Value> {
        match self {
            Transport::Bridged(c) => c.cap(name, input).await,
            Transport::Local(p) => p
                .registry
                .invoke(Actor::Human, name, input)
                .await
                .map_err(cap_err),
        }
    }

    /// The registry's capability list — the `cap` listing's source.
    /// Bridged: `GET /api/capabilities`; local: `registry.list`.
    pub async fn capabilities(&self) -> Result<Value> {
        match self {
            Transport::Bridged(c) => c.get("/api/capabilities").await,
            Transport::Local(p) => {
                let metas = p.registry.list(&Actor::Human);
                Ok(serde_json::to_value(metas)?)
            }
        }
    }

    /// Whether approvals require a passkey (`GET /api/passkeys` when
    /// bridged, the passkeys table otherwise).
    pub async fn passkeys_required(&self) -> Result<bool> {
        match self {
            Transport::Bridged(c) => Ok(c.get("/api/passkeys").await?["required"] == true),
            Transport::Local(p) => Ok(p.inventory.passkeys().count().await? > 0),
        }
    }

    /// Job rows newest-first — `GET /api/jobs` when bridged, the local
    /// runner otherwise. `JobRecord` isn't `Serialize` (the wire shape
    /// lives in remotease-web's `JobView`), so the local arm renders
    /// the same JSON shape by hand.
    pub async fn jobs(&self) -> Result<Value> {
        match self {
            Transport::Bridged(c) => c.get("/api/jobs").await,
            Transport::Local(p) => {
                let recs = p.jobs.list().await?;
                Ok(serde_json::json!(
                    recs.iter().map(Self::job_view).collect::<Vec<_>>()
                ))
            }
        }
    }

    pub async fn job(&self, id: i64) -> Result<Value> {
        match self {
            Transport::Bridged(c) => c.get(&format!("/api/jobs/{id}")).await,
            Transport::Local(p) => {
                let rec = p.jobs.get(remotease_jobs::JobId(id)).await?;
                Ok(Self::job_view(&rec))
            }
        }
    }

    pub async fn job_result(&self, id: i64) -> Result<Value> {
        match self {
            Transport::Bridged(c) => {
                Ok(c.get(&format!("/api/jobs/{id}/result")).await?["result"].clone())
            }
            Transport::Local(p) => Ok(p
                .jobs
                .result(remotease_jobs::JobId(id))
                .await?
                .unwrap_or(Value::Null)),
        }
    }

    pub async fn job_log(&self, id: i64) -> Result<Vec<String>> {
        match self {
            Transport::Bridged(c) => Ok(c.get(&format!("/api/jobs/{id}/log")).await?["lines"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|l| l.as_str().map(str::to_string))
                .collect()),
            Transport::Local(p) => Ok(p.jobs.read_log(remotease_jobs::JobId(id)).await?),
        }
    }

    /// The `GET /api/jobs` row shape (`remotease-web`'s `JobView`)
    /// built locally from a `JobRecord`, which is deliberately not
    /// `Serialize` upstream.
    fn job_view(rec: &remotease_jobs::JobRecord) -> Value {
        serde_json::json!({
            "id": rec.id.0,
            "capability": &rec.capability,
            "state": &rec.state,
            "checkpoint": &rec.checkpoint,
            "log_ref": &rec.log_ref,
            "actor": &rec.actor,
            "requires_approval": rec.requires_approval,
            "created_at": rec.created_at,
            "updated_at": rec.updated_at,
            "summary": &rec.summary,
        })
    }

    /// Release an awaiting job — `POST /api/jobs/{id}/approve` bridged,
    /// the runner's own `approve` locally.
    ///
    /// Once a passkey is enrolled, approval needs a passkey assertion,
    /// which a terminal cannot produce: bridged calls are refused by serve
    /// and point at the browser; local mode refuses outright (otherwise
    /// `--local` would be a way around the gate).
    /// Approve job `id` at the gate `step` the caller was shown; a job that
    /// has moved on to another step is refused rather than waved through.
    pub async fn approve(&self, id: i64, step: &str) -> Result<()> {
        match self {
            Transport::Bridged(c) => {
                match c
                    .post(
                        &format!("/api/jobs/{id}/approve"),
                        serde_json::json!({ "step": step }),
                    )
                    .await
                {
                    Ok(_) => Ok(()),
                    Err(e) if e.to_string().starts_with("passkey_required") => anyhow::bail!(
                        "job #{id} needs your passkey to approve: open {}/?view=jobs and approve it there",
                        c.page_base()
                    ),
                    Err(e) => Err(e),
                }
            }
            Transport::Local(p) => {
                if p.inventory.passkeys().count().await? > 0 {
                    anyhow::bail!(
                        "job #{id} needs your passkey to approve, which only works through \
                         `remotease serve` in the browser; --local cannot approve destructive steps \
                         once a passkey is enrolled"
                    );
                }
                Ok(p.jobs.approve_at(remotease_jobs::JobId(id), step).await?)
            }
        }
    }

    /// Stream a job's events as [`JobFrame`]s — bridged reads
    /// `/ws/jobs/{id}` (ticket-authed), local subscribes the runner's
    /// broadcast channel. Both end when the job reaches a terminal
    /// state; `awaiting` yields a frame the caller resolves.
    pub async fn watch_job(
        &self,
        id: i64,
        on_frame: &mut dyn FnMut(JobFrame) -> Result<bool>,
    ) -> Result<()> {
        match self {
            Transport::Bridged(c) => {
                // Live path: `/ws/jobs/{id}` streams log + state frames.
                // When the upgrade fails (older serve, a middlebox that
                // eats WS, the test mock's plain-HTTP API) fall back to
                // polling `GET /api/jobs/{id}` — a little chattier but
                // byte-compatible with the polling clients before us.
                match c.ws_connect(&format!("/ws/jobs/{id}")).await {
                    Ok(ws) => match tokio::time::timeout(
                        std::time::Duration::from_secs(420),
                        watch_job_ws(ws, on_frame),
                    )
                    .await
                    {
                        // The callback parked the watch at an approval
                        // gate, or the job reached a terminal state.
                        Ok(Ok(WsEnd::Stopped)) => Ok(()),
                        Ok(Ok(WsEnd::Ended(state))) if state.as_deref().is_some_and(terminal) => {
                            Ok(())
                        }
                        // The socket ended mid-job or hit the 7-minute
                        // deadline — finish over HTTP polling so the
                        // caller still sees the terminal state.
                        Ok(Ok(WsEnd::Ended(_))) | Err(_) => watch_job_poll(c, id, on_frame).await,
                        Ok(Err(e)) => Err(e),
                    },
                    Err(_) => watch_job_poll(c, id, on_frame).await,
                }
            }
            Transport::Local(p) => {
                // Snapshot first — subscribe-then-read ordering like the
                // server's stream_job keeps events coherent.
                use remotease_jobs::JobEvent;
                let jid = remotease_jobs::JobId(id);
                let mut rx = p.jobs.stream(jid);
                let rec = p.jobs.get(jid).await?;
                let (state, detail) = state_pair(&rec.state);
                if !on_frame(JobFrame {
                    kind: "snapshot",
                    text: String::new(),
                    state: Some(state.clone()),
                    detail,
                })? || terminal(&state)
                {
                    return Ok(());
                }
                loop {
                    let frame = match rx.recv().await {
                        Ok(JobEvent::Log { line }) => JobFrame {
                            kind: "log",
                            text: line,
                            state: None,
                            detail: None,
                        },
                        Ok(JobEvent::State { state }) => {
                            let (s, d) = state_pair(&state);
                            JobFrame {
                                kind: "state",
                                text: String::new(),
                                state: Some(s),
                                detail: d,
                            }
                        }
                        // Structured step status isn't rendered by this CLI
                        // watch loop yet (a later task, if ever) — skip it
                        // rather than surfacing an unmapped frame kind.
                        Ok(JobEvent::Step { .. }) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    let terminal = frame.state.as_deref().is_some_and(terminal);
                    if !on_frame(frame)? || terminal {
                        return Ok(());
                    }
                }
                Ok(())
            }
        }
    }

    /// `POST /api/shells` + `/ws/shells/{id}` + `DELETE` — bridge-only
    /// surfaces; `None` in local mode.
    #[allow(dead_code)]
    pub fn api(&self) -> Option<&ApiClient> {
        match self {
            Transport::Bridged(c) => Some(c),
            _ => None,
        }
    }
}

fn terminal(state: &str) -> bool {
    matches!(state, "done" | "failed" | "interrupted" | "cancelled")
}

/// `JobState` serializes as `{"state": "running"|"awaiting"|…, …}` —
/// same shape the JobView API emits. Extract the discriminant + the
/// detail slot (checkpoint step or error message).
fn state_pair(state: &remotease_jobs::JobState) -> (String, Option<String>) {
    let v = serde_json::to_value(state).unwrap_or_default();
    let name = v["state"].as_str().unwrap_or("unknown").to_string();
    let detail = v["step"]
        .as_str()
        .or_else(|| v["error"].as_str())
        .map(str::to_string);
    (name, detail)
}

/// Turn a `/ws/jobs/{id}` text frame into a [`JobFrame`]. Wire shape:
/// `{"kind":"snapshot","job":{…}}` once at subscribe, then internally
/// tagged `JobEvent`s — `{"kind":"log","line":…}` and
/// `{"kind":"state","state":{…}}`.
fn ws_job_frame(v: &Value) -> JobFrame {
    let state_of = |st: &Value| -> (Option<String>, Option<String>) {
        (
            st["state"].as_str().map(str::to_string),
            st["step"]
                .as_str()
                .or_else(|| st["error"].as_str())
                .map(str::to_string),
        )
    };
    match v["kind"].as_str() {
        Some("snapshot") => {
            let (state, detail) = state_of(&v["job"]["state"]);
            JobFrame {
                kind: "snapshot",
                text: String::new(),
                state,
                detail,
            }
        }
        Some("log") => JobFrame {
            kind: "log",
            text: v["line"].as_str().unwrap_or_default().to_string(),
            state: None,
            detail: None,
        },
        Some("state") => {
            let (state, detail) = state_of(&v["state"]);
            JobFrame {
                kind: "state",
                text: String::new(),
                state,
                detail,
            }
        }
        _ => JobFrame {
            kind: "unknown",
            text: String::new(),
            state: None,
            detail: None,
        },
    }
}

/// CapabilityError → anyhow with the wire code kept in the message so
/// `report_error`'s hint matching still works.
fn cap_err(e: CapabilityError) -> anyhow::Error {
    anyhow::anyhow!("{e}")
}

/// How the WS watch finished: `on_frame` parked it at an approval gate
/// (`Stopped`), or the socket/stream ended (`Ended`) — carrying the last
/// observed job state so the caller can fall back to HTTP polling when
/// the job hadn't reached a terminal state.
enum WsEnd {
    Stopped,
    Ended(Option<String>),
}

/// The live watch: `/ws/jobs/{id}` frames → [`JobFrame`] until the
/// stream closes, `on_frame` says stop, or the job is terminal — the
/// server keeps the socket open after a finished job's snapshot, so a
/// terminal state ends the watch instead of waiting for a frame that
/// never comes.
async fn watch_job_ws(
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    on_frame: &mut dyn FnMut(JobFrame) -> Result<bool>,
) -> Result<WsEnd> {
    use futures_util::{SinkExt, StreamExt};
    let (mut sink, mut stream) = ws.split();
    let mut last_state: Option<String> = None;
    while let Some(msg) = stream.next().await {
        let msg = match msg {
            Ok(m) => m,
            Err(_) => break,
        };
        match msg {
            tokio_tungstenite::tungstenite::Message::Close(_) => break,
            tokio_tungstenite::tungstenite::Message::Ping(p) => {
                let _ = sink
                    .send(tokio_tungstenite::tungstenite::Message::Pong(p))
                    .await;
                continue;
            }
            tokio_tungstenite::tungstenite::Message::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap_or_default();
                let frame = ws_job_frame(&v);
                if matches!(frame.kind, "state" | "snapshot")
                    && let Some(s) = &frame.state
                {
                    last_state = Some(s.clone());
                }
                if !on_frame(frame)? {
                    return Ok(WsEnd::Stopped);
                }
                if last_state.as_deref().is_some_and(terminal) {
                    return Ok(WsEnd::Ended(last_state));
                }
            }
            _ => {}
        }
    }
    Ok(WsEnd::Ended(last_state))
}

/// The fallback watch: poll `GET /api/jobs/{id}` + the log every 600ms,
/// emitting only *new* log lines and each distinct state until the job
/// reaches a terminal state or `on_frame` says stop. This is also the
/// path against serves that don't speak the job WS.
async fn watch_job_poll(
    c: &ApiClient,
    id: i64,
    on_frame: &mut dyn FnMut(JobFrame) -> Result<bool>,
) -> Result<()> {
    // Same 420s deadline the original wait_job enforced — a job that
    // can't finish in seven minutes needs `jobs watch`, not a poll.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(420);
    let mut seen_logs = 0usize;
    let mut last_state = String::new();
    loop {
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!(
                "job {id} did not reach a final state within 7 minutes — \
                 keep watching with `remotease jobs watch {id}`"
            );
        }
        let job = c.get(&format!("/api/jobs/{id}")).await?;
        let st = &job["state"];
        let state = st["state"].as_str().unwrap_or("unknown").to_string();
        let detail = st["step"]
            .as_str()
            .or_else(|| st["error"].as_str())
            .map(str::to_string);

        // New log lines since the last tick.
        let log = c.get(&format!("/api/jobs/{id}/log")).await;
        if let Ok(log) = log {
            let lines: Vec<String> = log["lines"]
                .as_array()
                .map(|ls| {
                    ls.iter()
                        .filter_map(|l| l.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            for line in lines.iter().skip(seen_logs) {
                if !on_frame(JobFrame {
                    kind: "log",
                    text: line.clone(),
                    state: None,
                    detail: None,
                })? {
                    return Ok(());
                }
            }
            seen_logs = lines.len();
        }

        if state != last_state {
            last_state = state.clone();
            if !on_frame(JobFrame {
                kind: "state",
                text: String::new(),
                state: Some(state.clone()),
                detail,
            })? {
                return Ok(());
            }
        }
        if terminal(&state) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The server's `JobEvent` serializes with an internal `kind` tag —
    /// `{"kind":"log","line":…}` / `{"kind":"state","state":{…}}` — not
    /// serde's external tagging. Decode what the wire actually sends.
    #[test]
    fn ws_job_frame_decodes_live_events() {
        let f = ws_job_frame(&json!({"kind": "log", "line": "step 1"}));
        assert_eq!(f.kind, "log");
        assert_eq!(f.text, "step 1");

        let f = ws_job_frame(&json!({
            "kind": "state",
            "state": { "state": "awaiting", "step": "harden" }
        }));
        assert_eq!(f.kind, "state");
        assert_eq!(f.state.as_deref(), Some("awaiting"));
        assert_eq!(f.detail.as_deref(), Some("harden"));

        let f = ws_job_frame(&json!({
            "kind": "state",
            "state": { "state": "failed", "error": "boom" }
        }));
        assert_eq!(f.state.as_deref(), Some("failed"));
        assert_eq!(f.detail.as_deref(), Some("boom"));

        let f = ws_job_frame(&json!({
            "kind": "snapshot",
            "job": { "state": { "state": "done" } }
        }));
        assert_eq!(f.kind, "snapshot");
        assert!(f.state.as_deref().is_some_and(terminal));
    }

    /// The externally-tagged shapes (`{"Log":{…}}`) never leave the
    /// server — frames that look like them must not decode as events.
    #[test]
    fn ws_job_frame_ignores_unexpected_shapes() {
        let f = ws_job_frame(&json!({"kind": "error", "code": "not_found"}));
        assert_eq!(f.kind, "unknown");
        let f = ws_job_frame(&json!({"Log": {"line": "external tag form"}}));
        assert_eq!(f.kind, "unknown");
    }
}

//! REST handlers, bearer auth, and the embedded-SPA fallback.

use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use remotease_jobs::{JobError, JobId, JobRecord};
use remotease_registry::{AGENT_SESSION_HEADER, Actor, CapabilityError, CapabilityMeta};
use remotease_shell::{CliKind, OpenOpts, ShellError, ShellId};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use tower::Service;

use crate::{AppState, PluginInfo};

/// The SPA build output (`ui/dist`). `build.rs` materializes a placeholder
/// `index.html` when `npm run build` has not produced one, so this always
/// has at least one asset.
#[derive(RustEmbed)]
#[folder = "../../ui/dist"]
struct UiAssets;

/// `GET /api/health` — the one unauthenticated route; used to check liveness.
pub async fn health() -> Json<Value> {
    Json(json!({"ok": true}))
}

/// `GET /api/version` — unauthenticated like `/api/health`: the build
/// identity the UI already shows, never secret material.
pub async fn version(State(state): State<AppState>) -> Json<crate::BuildInfo> {
    Json(state.build_info.clone())
}

/// `GET /api/capabilities` — what the registry exposes to a human caller.
pub async fn capabilities(State(state): State<AppState>) -> Json<Vec<CapabilityMeta>> {
    Json(state.registry.list(&Actor::Human))
}

#[derive(Debug, Deserialize)]
pub struct InvokeBody {
    input: Value,
}

/// `POST /api/cap/{name}` — invoke a capability as `Actor::Human`. The
/// registry performs schema validation, authz, and audit.
pub async fn invoke(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<InvokeBody>,
) -> Response {
    match state.registry.invoke(Actor::Human, &name, body.input).await {
        Ok(output) => Json(output).into_response(),
        Err(e) => capability_error(e),
    }
}

/// Longest accepted agent session id — the value lands verbatim in
/// `jobs.actor`/`audit.actor`, so it must stay bounded.
const MAX_AGENT_SESSION_LEN: usize = 128;

/// `POST /api/agent/session` — register an agent session: the server mints
/// the id a bridged `remotease mcp` subprocess then stamps on every
/// `/api/agent/*` call. Server-issued, not caller-chosen — audit rows can
/// never be attributed to an agent identity this serve did not create.
/// 429 once the live session cap is reached (see [`AgentSessions`]) —
/// registration fails predictably rather than growing state forever.
pub async fn agent_session(State(state): State<AppState>) -> Response {
    let id = ulid::Ulid::new().to_string();
    if state.agent_sessions.register(id.clone()).is_err() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"code": "rate_limited", "message": "too many live agent sessions on this serve"})),
        )
            .into_response();
    }
    Json(json!({"session_id": id})).into_response()
}

/// The `Actor::Agent` behind an `/api/agent/*` call, named by the
/// [`AGENT_SESSION_HEADER`] header. The id must be one this server issued
/// via `POST /api/agent/session` — a caller-supplied or stale id is
/// refused rather than trusted, so audit attribution stays authentic.
fn agent_actor(state: &AppState, headers: &HeaderMap) -> Result<Actor, (StatusCode, Json<Value>)> {
    let id = headers
        .get(AGENT_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= MAX_AGENT_SESSION_LEN);
    let registered = id.is_some_and(|id| state.agent_sessions.contains(id));
    match (id, registered) {
        (Some(id), true) => Ok(Actor::Agent(id.to_string())),
        (Some(_), false) => Err((
            StatusCode::FORBIDDEN,
            Json(
                json!({"code": "permission_denied", "message": "agent session id was not issued by this server — register with POST /api/agent/session"}),
            ),
        )),
        (None, _) => Err((
            StatusCode::BAD_REQUEST,
            Json(
                json!({"code": "invalid_input", "message": format!("missing or invalid {AGENT_SESSION_HEADER} header")}),
            ),
        )),
    }
}

/// `GET /api/agent/capabilities` — the agent-visible listing (`human_only`
/// capabilities hidden), mirroring the MCP server's `tools/list`.
pub async fn agent_capabilities(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match agent_actor(&state, &headers) {
        Ok(actor) => Json(state.registry.list(&actor)).into_response(),
        Err(err) => err.into_response(),
    }
}

/// `POST /api/agent/cap/{name}` — invoke a capability as
/// `Actor::Agent(session)`. The bridged `remotease mcp` subprocess calls
/// this so agent tool calls execute inside serve's own registry and job
/// runner — the same runner `/api/jobs/{id}/approve` gates and
/// `/ws/jobs/{id}` streams (spec §7.1 agent parity).
pub async fn agent_invoke(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<InvokeBody>,
) -> Response {
    let actor = match agent_actor(&state, &headers) {
        Ok(actor) => actor,
        Err(err) => return err.into_response(),
    };
    match state.registry.invoke(actor, &name, body.input).await {
        Ok(output) => Json(output).into_response(),
        Err(e) => capability_error(e),
    }
}

/// `POST /mcp/{token}` — a remote agent shell's MCP calls arriving over
/// its ssh `-R` forward. The `{token}` path segment is the whole
/// credential: it resolves to the shell's session via the transport and
/// every capability the session invokes audits as
/// `Actor::Agent(<shell session id>)`. Unknown or revoked tokens answer
/// 404 without constructing an `McpServer`; no platform bearer is
/// consulted — the box never holds one.
pub async fn mcp_bridge(
    State(state): State<AppState>,
    Path(token): Path<String>,
    req: Request,
) -> Response {
    let Some(mut service) = state
        .mcp_transport
        .as_ref()
        .and_then(|transport| transport.service(&token))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    service
        .call(req)
        .await
        .unwrap_or_else(|e| match e {})
        .map(axum::body::Body::new)
}

/// `GET /api/plugins` — live plugin list: the manager republishes it on
/// every rescan/consent/revoke, so this reflects current consent state,
/// not a boot snapshot. Plugins register their capabilities on the same
/// spine, so they also appear under `/api/capabilities`.
pub async fn list_plugins(State(state): State<AppState>) -> Json<Vec<PluginInfo>> {
    Json(state.plugins.read().await.clone())
}

/// `GET /api/jobs` — all durable job rows, oldest first.
pub async fn list_jobs(State(state): State<AppState>) -> Response {
    match state.jobs.list().await {
        Ok(recs) => Json(recs.into_iter().map(JobView::from).collect::<Vec<_>>()).into_response(),
        Err(e) => job_error(e),
    }
}

/// `GET /api/jobs/{id}` — one job row.
pub async fn get_job(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.jobs.get(JobId(id)).await {
        Ok(rec) => Json(JobView::from(rec)).into_response(),
        Err(e) => job_error(e),
    }
}

#[derive(Debug, Deserialize)]
pub struct OpenShellBody {
    /// Which CLI to spawn (`claude` | `devin` | `codex` | `gemini` | `sh`).
    pub cli: CliKind,
    /// Working directory for the spawned CLI: a local path for a local
    /// shell, a path on the box when `vps_id` is set — where it defaults
    /// to the SSH user's home instead of this host's.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// When present, the shell runs on this managed box via
    /// `ShellManager::open_remote` — an `ssh -tt` under the pty whose
    /// MCP bridge rides the `-R` forward — instead of spawning locally.
    #[serde(default)]
    pub vps_id: Option<i64>,
    /// Launch as a Remotease **operator**: the CLI starts in an isolated
    /// workspace with a generated brief + the platform's MCP wiring, and —
    /// where the CLI supports it — locked to the Remotease tools. Local
    /// agent CLIs only: not combinable with `vps_id` or `cli: "sh"`.
    #[serde(default)]
    pub operator: bool,
    /// Reopen a `shell_history` row: cli/cwd/box/operator come from the
    /// row. A live shell of that row is re-attached instead of spawning.
    #[serde(default)]
    pub history_id: Option<i64>,
    /// `vps_id` only: the OS user to run as. Omitted means the box's
    /// orchestration identity (today's behavior). Resolves to a direct
    /// login when that user has its own key credential configured,
    /// otherwise the agent CLI runs via `sudo -u <user>`.
    #[serde(default)]
    pub user: Option<String>,
}

/// `POST /api/shells` — open an agent shell: writes the context doc + MCP
/// fragment, spawns the CLI under a PTY, returns its id for
/// `/ws/shells/{id}`. Missing binaries come back as `cli_not_installed`
/// with the install hint the UI should surface.
///
/// With `vps_id` the shell is remote: the manager probes/pins the box and
/// spawns `ssh -tt` under the pty, so the request fails with that path's
/// own errors (unknown box → 404, unreachable → 502, no key ref or unsafe
/// remote `cwd` → 400) rather than ever falling back to a local spawn.
pub async fn open_shell(
    State(state): State<AppState>,
    Json(mut body): Json<OpenShellBody>,
) -> Response {
    let Some(manager) = &state.shells else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"code": "unavailable", "message": "agent shells are not configured on this server"})),
        )
            .into_response();
    };
    let opts = OpenOpts {
        history_id: body.history_id,
        name: None,
        os_user: body.user.clone(),
    };
    if let Some(hid) = body.history_id {
        if let Some(live) = manager
            .list()
            .into_iter()
            .find(|s| s.history_id == Some(hid) && !s.exited)
        {
            return Json(json!({"id": live.id})).into_response();
        }
        match manager.history().get(hid).await {
            Ok(Some(row)) => {
                let Some(cli) = CliKind::parse(&row.cli) else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"code": "invalid_input", "message": "saved session has an unknown cli"})),
                    )
                        .into_response();
                };
                body.cli = cli;
                body.cwd = row.cwd.map(PathBuf::from);
                body.vps_id = row.vps_id;
                body.operator = row.operator;
            }
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"code": "not_found", "message": "no such saved session"})),
                )
                    .into_response();
            }
            Err(e) => return history_error(e),
        }
    }
    if body.operator {
        if body.vps_id.is_some() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"code": "invalid_input", "message": "operator mode is local-only for now (omit vps_id)"})),
            )
                .into_response();
        }
        return match manager.open_operator_opts(body.cli, opts).await {
            Ok((id, info)) => Json(json!({"id": id.0, "operator": info})).into_response(),
            Err(e) => shell_error(e),
        };
    }
    if let Some(vps_id) = body.vps_id {
        // `cwd` is a path on the box — the remote command's own
        // validation rejects anything unquotable; absent means the SSH
        // user's home (a bare `cd`), so no local-home fallback here.
        let cwd = body.cwd.as_ref().map(|p| p.to_string_lossy().into_owned());
        return match manager
            .open_remote_opts(Actor::Human, vps_id, body.cli, cwd.as_deref(), opts)
            .await
        {
            Ok(id) => Json(json!({"id": id.0})).into_response(),
            Err(e) => shell_error(e),
        };
    }
    let cwd = body
        .cwd
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"));
    match manager.open_opts(body.cli, &cwd, opts).await {
        Ok(id) => Json(json!({"id": id.0})).into_response(),
        Err(e) => shell_error(e),
    }
}

/// `GET /api/shells` — the live session rows `remotease shell list` and
/// the UI's shell tab render: id, cli, remote host id if any, exited.
pub async fn list_shells(State(state): State<AppState>) -> Response {
    let Some(manager) = &state.shells else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"code": "unavailable", "message": "agent shells are not configured on this server"})),
        )
            .into_response();
    };
    let shells: Vec<Value> = manager
        .list()
        .into_iter()
        .map(|s| {
            json!({
                "id": s.id,
                "cli": s.cli,
                "vps_id": s.vps_id,
                "exited": s.exited,
                "cwd": s.cwd,
                "operator": s.operator,
                "seq": s.seq,
                "history_id": s.history_id,
            })
        })
        .collect();
    Json(json!({ "shells": shells })).into_response()
}

/// `DELETE /api/shells/{id}` — kill the shell's child process and drop
/// the session. Closing an id that is already gone returns 404.
pub async fn close_shell(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(manager) = &state.shells else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"code": "unavailable", "message": "agent shells are not configured on this server"})),
        )
            .into_response();
    };
    match manager.close(&ShellId(id)).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => shell_error(e),
    }
}

/// `POST /api/ws-ticket` — mint a single-use WS upgrade ticket bound to
/// the caller's session token. A browser mints one immediately before
/// each `new WebSocket` and trades it via `?ticket=` on the upgrade —
/// the session token itself never crosses the WS handshake (not in the
/// URL, not in `Sec-WebSocket-Protocol`). The ticket is 30s-lived and
/// redeemed exactly once, so a leaked upgrade URL grants nothing.
pub async fn ws_ticket(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "ticket": state.ws_tickets.mint(state.session_token()) }))
}

/// `GET /api/jobs/{id}/result` — the JSON value the job's handler
/// returned, persisted under the runner's `_jobs` app_kv scope. `null`
/// while the job is in-flight or when it finished without a result.
pub async fn job_result(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.jobs.get(JobId(id)).await {
        Ok(_) => match state.jobs.result(JobId(id)).await {
            Ok(value) => Json(json!({"result": value})).into_response(),
            Err(e) => job_error(e),
        },
        Err(e) => job_error(e),
    }
}

/// `GET /api/jobs/{id}/log` — the job's durable log backlog (oldest
/// first). The WS stream only carries lines emitted after subscribe, so
/// this is how a viewer — in particular an approver deciding on a parked
/// checkpoint — sees what the job did before it attached.
pub async fn job_log(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.jobs.get(JobId(id)).await {
        Ok(_) => match state.jobs.read_log(JobId(id)).await {
            Ok(lines) => Json(json!({ "lines": lines })).into_response(),
            Err(e) => job_error(e),
        },
        Err(e) => job_error(e),
    }
}

/// `POST /api/jobs/{id}/approve` — release a job paused at a destructive
/// checkpoint. Approval is a human act: it reaches the runner as
/// `Actor::Human` because only a bearer-token holder can call this.
/// Approve a job parked at a destructive step. Once a passkey is enrolled
/// the body must carry a passkey assertion for this job's challenge
/// (`POST /api/passkeys/assert/options {purpose: "approve", job_id}`):
/// the bearer token alone is no longer enough.
pub async fn approve_job(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: axum::body::Bytes,
) -> Response {
    #[derive(serde::Deserialize, Default)]
    struct ApproveBody {
        assertion: Option<crate::passkeys::Assertion>,
        /// The gate the approver was looking at. When present, an approval
        /// is refused if the job has since moved to a different step.
        step: Option<String>,
    }
    let parsed = if body.iter().all(u8::is_ascii_whitespace) {
        ApproveBody::default()
    } else {
        match serde_json::from_slice::<ApproveBody>(&body) {
            Ok(b) => b,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"code": "invalid_input", "message": e.to_string()})),
                )
                    .into_response();
            }
        }
    };
    if let Err(denied) = crate::passkeys::gate_approval(&state, id, parsed.assertion.as_ref()).await
    {
        return denied;
    }
    let result = match &parsed.step {
        Some(step) => state.jobs.approve_at(JobId(id), step).await,
        None => state.jobs.approve(JobId(id)).await,
    };
    match result {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => job_error(e),
    }
}

/// `POST /api/jobs/{id}/cancel` — cooperatively stop a job. Valid from
/// `queued`/`running`/`awaiting`; refused (409) once the job is terminal,
/// including an already-`cancelled` one.
pub async fn cancel_job(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.jobs.cancel(JobId(id)).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => job_error(e),
    }
}

/// The `jobs` row as served over the API. `JobRecord` is not `Serialize`
/// upstream, so the wire shape is owned here.
#[derive(Debug, Serialize)]
pub struct JobView {
    pub id: i64,
    pub capability: String,
    pub state: remotease_jobs::JobState,
    pub checkpoint: Option<String>,
    pub log_ref: Option<String>,
    pub actor: Actor,
    pub requires_approval: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub steps: Vec<remotease_jobs::StepState>,
    pub summary: Option<String>,
}

impl From<JobRecord> for JobView {
    fn from(r: JobRecord) -> Self {
        Self {
            id: r.id.0,
            capability: r.capability,
            state: r.state,
            checkpoint: r.checkpoint,
            log_ref: r.log_ref,
            actor: r.actor,
            requires_approval: r.requires_approval,
            created_at: r.created_at,
            updated_at: r.updated_at,
            steps: r.steps,
            summary: r.summary,
        }
    }
}

/// Bearer-token gate for every `/api/*` (except `/api/health`) and `/ws/*`
/// route. A browser `WebSocket` cannot carry headers, so browser upgrades
/// authenticate with `?ticket=` — a single-use, 30-second ticket minted by
/// `POST /api/ws-ticket` — and the session token never crosses the
/// handshake at all (it is NOT read from `Sec-WebSocket-Protocol` — the
/// header now negotiates only the `remotease.bearer` marker).
///
/// Deprecated compat: `?token=` is still accepted on `/ws/*` for
/// non-browser clients that cannot mint a ticket first. New clients
/// should mint a ticket instead; the UI never uses either token path.
/// `POST /api/token/rotate` — replace the session token. Needs a
/// passkey assertion once one is enrolled, so a token-holding agent cannot
/// lock the human out. Every other session (and all WS tickets) stop
/// working at once; the response carries the new token for this browser.
pub async fn rotate_token(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    #[derive(serde::Deserialize)]
    struct RotateBody {
        assertion: Option<crate::passkeys::Assertion>,
    }
    let assertion = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        match serde_json::from_slice::<RotateBody>(&body) {
            Ok(b) => b.assertion,
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    };
    let Some(rotator) = state.token_rotator.clone() else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "token rotation is not available",
        )
            .into_response();
    };
    if let Err(r) = crate::passkeys::gate_rotation(&state, assertion.as_ref()).await {
        return r;
    }
    match rotator() {
        Ok(token) => {
            state.set_session_token(&token);
            state.ws_tickets.clear();
            Json(json!({ "token": token })).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// `POST /api/backup` — download a `.tar.gz` of the inventory database and
/// sealed secrets. The master key is deliberately never included here (it
/// would make the download a full credential dump); `remotease backup`
/// on the machine can include it. Passkey-gated once one is enrolled.
pub async fn download_backup(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    #[derive(serde::Deserialize)]
    struct BackupBody {
        assertion: Option<crate::passkeys::Assertion>,
    }
    let assertion = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        match serde_json::from_slice::<BackupBody>(&body) {
            Ok(b) => b.assertion,
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    };
    let Some(provider) = state.backup_provider.clone() else {
        return (StatusCode::NOT_IMPLEMENTED, "backup is not available").into_response();
    };
    if let Err(r) = crate::passkeys::gate_backup(&state, assertion.as_ref()).await {
        return r;
    }
    match provider().await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "application/gzip"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"remotease-backup.tar.gz\"",
                ),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

pub async fn require_token(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if authorized(&state, &req) {
        next.run(req).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

fn authorized(state: &AppState, req: &Request) -> bool {
    if let Some(value) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        return value
            .strip_prefix("Bearer ")
            .is_some_and(|t| tokens_equal(t.as_bytes(), state.session_token().as_bytes()));
    }
    if req.uri().path().starts_with("/ws/")
        && let Some(q) = req.uri().query()
    {
        let mut ticket_ok = false;
        let mut token_ok = false;
        for pair in q.split('&') {
            if let Some(t) = pair.strip_prefix("ticket=") {
                // Redemption consumes the ticket — single-use even when
                // the same request also carries a valid `?token=`.
                ticket_ok = state.ws_tickets.redeem(t, &state.session_token());
            } else if let Some(t) = pair.strip_prefix("token=") {
                token_ok = tokens_equal(t.as_bytes(), state.session_token().as_bytes());
            }
        }
        if token_ok && !ticket_ok {
            // Deprecated path — logged so operators can spot clients
            // still putting the session token in the URL (docs/agent-shell.md).
            tracing::warn!(path = %req.uri().path(), "ws upgrade used deprecated ?token= auth — migrate to /api/ws-ticket");
        }
        return ticket_ok || token_ok;
    }
    false
}

/// Length-safe constant-time compare for the session token: `==` on
/// strings early-exits at the first mismatch, leaking match length via
/// timing. Shared-secret comparisons only — the ticket store uses it
/// for its session binding too.
pub(crate) fn tokens_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Everything outside `/api`/`/ws`: the embedded SPA. In dev mode
/// (`REMOTEASE_UI_DEV`) non-API GETs redirect to the Vite server, which
/// proxies API and socket traffic back here.
/// Fallback for everything under `/api` that no route claims.
pub async fn api_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({"error": "not_found"})),
    )
        .into_response()
}

pub async fn static_or_index(State(state): State<AppState>, uri: Uri) -> Response {
    if let Some(dev) = &state.ui_dev_url {
        let target = format!(
            "{}{}",
            dev.trim_end_matches('/'),
            uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/")
        );
        return Redirect::temporary(&target).into_response();
    }
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    // Unknown paths fall back to index.html so client-side routes work.
    UiAssets::get(path)
        .or_else(|| UiAssets::get("index.html"))
        .map(|file| asset_response(path, file))
        .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
}

fn asset_response(path: &str, file: rust_embed::EmbeddedFile) -> Response {
    let mut resp = (
        [(header::CONTENT_TYPE, file.metadata.mimetype().to_owned())],
        file.data.to_vec(),
    )
        .into_response();
    // sw.js is the one embedded asset that must always revalidate: the
    // browser's service-worker update check honors HTTP cache, and a
    // stale worker pins the app-shell cache underneath it.
    if path == "sw.js" {
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache"),
        );
    }
    resp
}

fn capability_error(e: CapabilityError) -> Response {
    let status = match e {
        CapabilityError::NotFound(_) => StatusCode::NOT_FOUND,
        CapabilityError::PermissionDenied(_) => StatusCode::FORBIDDEN,
        CapabilityError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        CapabilityError::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
        CapabilityError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        CapabilityError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let mut body = json!({"code": e.code(), "message": e.to_string()});
    if let CapabilityError::RateLimited { retry_after_ms } = e {
        body["retry_after_ms"] = json!(retry_after_ms);
    }
    (status, Json(body)).into_response()
}

/// `GET /api/shells/history` — recent sessions started from Remotease,
/// newest first, each with the id of its live shell when one is running.
pub async fn list_shell_history(State(state): State<AppState>) -> Response {
    let Some(manager) = &state.shells else {
        return shells_unavailable();
    };
    let live = manager.list();
    match manager.history().list().await {
        Ok(rows) => {
            let sessions: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    let live_shell_id = live
                        .iter()
                        .find(|s| s.history_id == Some(r.id) && !s.exited)
                        .map(|s| s.id.clone());
                    json!({
                        "id": r.id,
                        "name": r.name,
                        "cli": r.cli,
                        "cwd": r.cwd,
                        "vps_id": r.vps_id,
                        "operator": r.operator,
                        "created_at": r.created_at,
                        "last_opened_at": r.last_opened_at,
                        "ended_at": r.ended_at,
                        "live_shell_id": live_shell_id,
                    })
                })
                .collect();
            Json(json!({ "sessions": sessions })).into_response()
        }
        Err(e) => history_error(e),
    }
}

#[derive(Debug, Deserialize)]
pub struct RenameHistoryBody {
    pub name: String,
}

/// `PATCH /api/shells/history/{id}` — rename a saved session.
pub async fn rename_shell_history(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<RenameHistoryBody>,
) -> Response {
    let Some(manager) = &state.shells else {
        return shells_unavailable();
    };
    match manager.history().rename(id, &body.name).await {
        Ok(true) => Json(json!({"ok": true})).into_response(),
        Ok(false) => history_not_found(),
        Err(e) => history_error(e),
    }
}

/// `DELETE /api/shells/history/{id}` — forget a saved session (a live
/// shell, if any, keeps running; it just stops being listed after exit).
pub async fn delete_shell_history(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let Some(manager) = &state.shells else {
        return shells_unavailable();
    };
    match manager.history().delete(id).await {
        Ok(true) => Json(json!({"ok": true})).into_response(),
        Ok(false) => history_not_found(),
        Err(e) => history_error(e),
    }
}

fn shells_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"code": "unavailable", "message": "agent shells are not configured on this server"})),
    )
        .into_response()
}

fn history_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"code": "not_found", "message": "no such saved session"})),
    )
        .into_response()
}

fn history_error(e: remotease_inventory::InventoryError) -> Response {
    let (status, code) = match e {
        remotease_inventory::InventoryError::InvalidEntry(_) => {
            (StatusCode::BAD_REQUEST, "invalid_input")
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
    };
    (
        status,
        Json(json!({"code": code, "message": e.to_string()})),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct FsDirsQuery {
    #[serde(default)]
    pub path: Option<PathBuf>,
}

/// Most subdirectories one listing returns.
const FS_DIRS_MAX: usize = 500;

/// `GET /api/fs/dirs?path=` — the subdirectories of a local directory
/// (home when omitted), for the Terminal's "Start in" picker. Directory
/// names only: no files, no contents, dot-directories hidden.
pub async fn fs_dirs(Query(q): Query<FsDirsQuery>) -> Response {
    let bad = |msg: String| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"code": "invalid_input", "message": msg})),
        )
            .into_response()
    };
    let start = q
        .path
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"));
    let path = match tokio::fs::canonicalize(&start).await {
        Ok(p) => p,
        Err(e) => return bad(format!("{}: {e}", start.display())),
    };
    let mut rd = match tokio::fs::read_dir(&path).await {
        Ok(r) => r,
        Err(e) => return bad(format!("{}: {e}", path.display())),
    };
    let mut names = Vec::new();
    while let Ok(Some(entry)) = rd.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        // `metadata` follows symlinks: a link to a directory is a directory.
        if tokio::fs::metadata(entry.path())
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            names.push(name);
        }
    }
    names.sort_by_key(|n| n.to_lowercase());
    let truncated = names.len() > FS_DIRS_MAX;
    names.truncate(FS_DIRS_MAX);
    Json(json!({
        "path": path,
        "parent": path.parent(),
        "dirs": names,
        "truncated": truncated,
    }))
    .into_response()
}

fn shell_error(e: ShellError) -> Response {
    // A capability invoke inside `open_remote` keeps that capability's
    // own code/status rather than collapsing to 500.
    if let ShellError::Capability(cap) = e {
        return capability_error(cap);
    }
    let status = match e {
        ShellError::CliNotInstalled { .. } => StatusCode::UNPROCESSABLE_ENTITY,
        ShellError::NotFound(_) => StatusCode::NOT_FOUND,
        ShellError::RemoteNotConfigured => StatusCode::SERVICE_UNAVAILABLE,
        ShellError::VpsUnreachable { .. } => StatusCode::BAD_GATEWAY,
        ShellError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let mut body = json!({"code": e.code(), "message": e.to_string()});
    if let ShellError::CliNotInstalled {
        name, install_hint, ..
    } = &e
    {
        body["name"] = json!(name);
        body["install_hint"] = json!(install_hint);
    }
    (status, Json(body)).into_response()
}

fn job_error(e: JobError) -> Response {
    let (status, code) = match e {
        JobError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
        JobError::NotAwaiting(_) => (StatusCode::CONFLICT, "conflict"),
        JobError::NotCancellable(_) => (StatusCode::CONFLICT, "conflict"),
        JobError::GateMoved { .. } => (StatusCode::CONFLICT, "gate_moved"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
    };
    (
        status,
        Json(json!({"code": code, "message": e.to_string()})),
    )
        .into_response()
}

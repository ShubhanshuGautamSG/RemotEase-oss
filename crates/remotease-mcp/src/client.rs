//! Loopback client for the running `remotease serve`, used by the
//! bridged MCP server so agent tool calls execute inside serve's own
//! registry and job runner — the same runner `/api/jobs/{id}/approve`
//! gates and `/ws/jobs/{id}` streams.

use std::net::SocketAddr;
use std::time::Duration;

use remotease_registry::{AGENT_SESSION_HEADER, CapabilityError, CapabilityMeta};
use serde_json::{Value, json};

/// How long a single forwarded call may take before giving up. Serves
/// are local; a request still in flight past this is a wedged platform.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// HTTP client carrying the session token + this MCP server's agent
/// session id. The token comes from the same `config.json` `serve` uses —
/// it stays inside the `remotease mcp` subprocess; the agent CLI only
/// ever talks MCP over stdio.
pub struct PlatformClient {
    http: reqwest::Client,
    /// `http://{bind}` — serve only ever listens on loopback.
    base: String,
    token: String,
    session_id: String,
}

impl PlatformClient {
    /// `session_id` comes from serve's `POST /api/agent/session` — the
    /// server mints it, so `/api/agent/*` can verify attribution. Empty
    /// until `register` succeeds.
    pub fn new(bind: SocketAddr, token: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: format!("http://{bind}"),
            token,
            session_id: String::new(),
        }
    }

    /// The MCP session id this client forwards as the agent actor.
    /// Server-issued by `register`; empty before that.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Register with serve: `POST /api/agent/session` mints this client's
    /// server-side agent identity. Fails closed — a non-2xx or an
    /// unreachable bind means no bridge, never a guessed id.
    async fn register(&mut self) -> bool {
        let res = self
            .http
            .post(format!("{}/api/agent/session", self.base))
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(2))
            .send()
            .await;
        let Ok(res) = res else { return false };
        if !res.status().is_success() {
            return false;
        }
        let Ok(body) = res.json::<Value>().await else {
            return false;
        };
        let Some(id) = body["session_id"].as_str() else {
            return false;
        };
        self.session_id = id.to_string();
        true
    }

    /// `true` when a `serve` holding our session token answers on `bind`
    /// and registers this client — anything else on the socket (a foreign
    /// listener, or a serve for a different data dir whose token rejects
    /// us) does not count. Retried briefly so a serve still booting is
    /// found rather than silently bypassed into local mode.
    pub async fn probe(&mut self) -> bool {
        for attempt in 0..5 {
            if self.register().await {
                return true;
            }
            if attempt < 4 {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
        false
    }

    /// The agent-visible capability list (`tools/list` equivalent).
    pub async fn capabilities(&self) -> Result<Vec<CapabilityMeta>, CapabilityError> {
        let res = self
            .http
            .get(format!("{}/api/agent/capabilities", self.base))
            .bearer_auth(&self.token)
            .header(AGENT_SESSION_HEADER, &self.session_id)
            .timeout(CALL_TIMEOUT)
            .send()
            .await
            .map_err(unreachable)?;
        if !res.status().is_success() {
            return Err(CapabilityError::Internal(format!(
                "capability list failed: {}",
                res.status()
            )));
        }
        res.json::<Vec<CapabilityMeta>>()
            .await
            .map_err(|e| CapabilityError::Internal(format!("capability list unreadable: {e}")))
    }

    /// `POST /api/agent/cap/{name}` — serve invokes the capability as
    /// `Actor::Agent(session_id)`, so a submitted job runs in its runner.
    pub async fn invoke(&self, name: &str, input: Value) -> Result<Value, CapabilityError> {
        let res = self
            .http
            .post(format!("{}/api/agent/cap/{name}", self.base))
            .bearer_auth(&self.token)
            .header(AGENT_SESSION_HEADER, &self.session_id)
            .json(&json!({ "input": input }))
            .timeout(CALL_TIMEOUT)
            .send()
            .await
            .map_err(unreachable)?;
        if res.status().is_success() {
            return res
                .json::<Value>()
                .await
                .map_err(|e| CapabilityError::Internal(format!("invoke output unreadable: {e}")));
        }
        // Error envelope is `{code, message}` — rebuild the typed error
        // so `call_tool` can keep distinguishing unroutable tool names.
        let body = res.json::<Value>().await.unwrap_or_default();
        let message = body["message"]
            .as_str()
            .unwrap_or("capability call failed")
            .to_string();
        Err(match body["code"].as_str() {
            Some("not_found") => CapabilityError::NotFound(message),
            Some("permission_denied") => CapabilityError::PermissionDenied(message),
            Some("invalid_input") => CapabilityError::InvalidInput(message),
            _ => CapabilityError::Internal(message),
        })
    }
}

fn unreachable(e: reqwest::Error) -> CapabilityError {
    CapabilityError::Internal(format!("remotease serve unreachable: {e}"))
}

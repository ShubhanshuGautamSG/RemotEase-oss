//! The loopback API client every bridged command shares — the same
//! `/api/cap/*`, `/api/jobs/*`, `/api/shells`, and `/ws/*` surface the
//! web UI drives, called as `Actor::Human`: the session token from this
//! config IS the human session.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use remotease_core::config::Config;
use serde_json::Value;

/// The ws-ticket auth handshake the web surface expects: browsers trade
/// a single-use `?ticket=` query param; we do the same.
const WS_AUTH_PROTOCOL: &str = "remotease.bearer";

pub struct ApiClient {
    pub http: reqwest::Client,
    pub base: String,
    pub token: String,
    pub bind: SocketAddr,
}

impl ApiClient {
    /// The browser URL for this serve: `localhost`, not the loopback IP,
    /// because passkey approvals (WebAuthn) refuse IP-address origins.
    pub fn page_base(&self) -> String {
        format!("http://localhost:{}", self.bind.port())
    }

    pub fn new(config: &Config) -> Self {
        Self {
            // The serve is on loopback and every request carries the session
            // bearer token: never route it through HTTP(S)_PROXY/ALL_PROXY
            // (a proxy would see the token, and the health probe could fail
            // and silently flip the CLI into local mode).
            http: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("build loopback http client"),
            base: format!("http://{}", config.bind),
            token: config.session_token.clone(),
            bind: config.bind,
        }
    }

    /// `GET /api/health` — cheap liveness probe deciding bridge vs local.
    pub async fn probe(&self) -> bool {
        self.http
            .get(format!("{}/api/health", self.base))
            .timeout(Duration::from_millis(400))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// `POST /api/cap/{name}` — invoke `name` as the human actor.
    pub async fn cap(&self, name: &str, input: Value) -> Result<Value> {
        self.send(
            self.http
                .post(format!("{}/api/cap/{name}", self.base))
                .json(&serde_json::json!({ "input": input })),
        )
        .await
    }

    /// `GET <path>` — `/api/jobs`, `/api/jobs/{id}`, …
    pub async fn get(&self, path: &str) -> Result<Value> {
        self.send(self.http.get(format!("{}{path}", self.base)))
            .await
    }

    /// `POST <path>` with a JSON body — `/api/shells`,
    /// `/api/jobs/{id}/approve`, …
    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.send(self.http.post(format!("{}{path}", self.base)).json(&body))
            .await
    }

    /// `DELETE <path>` — `/api/shells/{id}`.
    pub async fn delete(&self, path: &str) -> Result<Value> {
        self.send(self.http.delete(format!("{}{path}", self.base)))
            .await
    }

    /// Mint a single-use ticket the `/ws/*` upgrade redeems as
    /// `?ticket=` — mirrors how the browser auths WebSockets.
    pub async fn ws_ticket(&self) -> Result<String> {
        let out = self.post("/api/ws-ticket", serde_json::json!({})).await?;
        out["ticket"]
            .as_str()
            .map(str::to_string)
            .context("ws-ticket response missing ticket")
    }

    /// Open a `/ws/*` socket, authenticated by a fresh ticket.
    /// Returns the tungstenite stream for the caller's select loop.
    pub async fn ws_connect(
        &self,
        path: &str,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    > {
        let ticket = self.ws_ticket().await?;
        let url = format!("ws://{}{path}?ticket={ticket}", self.bind);
        // `IntoClientRequest` populates Sec-WebSocket-Key & friends — a
        // hand-built `Request::builder()` would not (tungstenite only
        // validates them), which is why we go through it first.
        let mut req =
            tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
                url.as_str(),
            )
            .context("building ws request")?;
        req.headers_mut().insert(
            tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL,
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_AUTH_PROTOCOL),
        );
        let (stream, _resp) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| anyhow::anyhow!("ws upgrade to {path} failed: {e}"))?;
        Ok(stream)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let res = req
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "no remotease serve answering on {} — start `remotease serve` \
                     or pass --local ({})",
                    self.bind,
                    e.without_url(),
                )
            })?;
        if !res.status().is_success() {
            let body: Value = res.json().await.unwrap_or_default();
            anyhow::bail!(
                "{}: {}",
                body["code"].as_str().unwrap_or("error"),
                body["message"].as_str().unwrap_or("request failed")
            );
        }
        res.json().await.context("unreadable API response")
    }
}

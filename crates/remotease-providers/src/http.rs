//! The shared HTTP client every adapter call goes through.
//!
//! Constraints (M3 global rules): 15s per-request timeout, `remotease/<ver>`
//! user-agent, redirects never followed, and no secret material may appear in
//! any log or error produced here — `bearer_auth` takes the token straight
//! from [`LinkedToken`] into the request header and nothing else sees it.

use std::time::Duration;

use reqwest::{RequestBuilder, StatusCode};

use crate::{LinkedToken, ProviderError};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Wraps `reqwest::Client` with the platform's provider-HTTP rules and an
/// optional base-URL override used by fixture tests.
pub struct HttpClient {
    client: reqwest::Client,
    /// Test-only override for the adapter's API base. `None` in production.
    base_url_override: Option<String>,
}

impl HttpClient {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("remotease/", env!("CARGO_PKG_VERSION")))
            // Never follow redirects: a redirect to another host would carry
            // the Authorization header to somewhere we don't control.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client with fixed config builds");
        Self {
            client,
            base_url_override: debug_base_url_from_env(),
        }
    }

    /// Point every request at `base_url` instead of the adapter's real API —
    /// used by fixture tests against a local stub server.
    #[cfg(feature = "test-support")]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url_override = Some(base_url.into().trim_end_matches('/').to_owned());
        self
    }

    /// Resolve `path` against the test override when set, else the adapter's
    /// production base. `path` must start with `/`.
    pub fn url(&self, default_base: &str, path: &str) -> String {
        debug_assert!(path.starts_with('/'), "path must start with /: {path}");
        let base = self
            .base_url_override
            .as_deref()
            .unwrap_or_else(|| default_base.trim_end_matches('/'));
        format!("{base}{path}")
    }

    /// The underlying client, for adapters that authenticate with
    /// something other than a bearer token (Oracle's request signature).
    /// Keeps the same timeout/redirect/user-agent rules.
    pub(crate) fn raw(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn get(&self, url: &str, token: &LinkedToken) -> RequestBuilder {
        self.client.get(url).bearer_auth(token.expose())
    }

    pub fn post_json(
        &self,
        url: &str,
        token: &LinkedToken,
        body: &serde_json::Value,
    ) -> RequestBuilder {
        self.client.post(url).bearer_auth(token.expose()).json(body)
    }

    pub fn delete(&self, url: &str, token: &LinkedToken) -> RequestBuilder {
        self.client.delete(url).bearer_auth(token.expose())
    }
}

/// Browser e2e runs point the provider adapters at a local mock instead
/// of a paid cloud API with `REMOTEASE_TEST_PROVIDER_BASE_URL`. The hook
/// exists only in debug builds: a release binary never reads it, so the
/// environment can't redirect a real token to another host.
#[cfg(debug_assertions)]
fn debug_base_url_from_env() -> Option<String> {
    std::env::var("REMOTEASE_TEST_PROVIDER_BASE_URL")
        .ok()
        .filter(|v| v.starts_with("http://127.0.0.1:") || v.starts_with("http://localhost:"))
        .map(|v| v.trim_end_matches('/').to_owned())
}

#[cfg(not(debug_assertions))]
fn debug_base_url_from_env() -> Option<String> {
    None
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Map a response to [`ProviderError`] on non-success status.
///
/// The returned `Api` message is extracted from a JSON body's `message`/`error`
/// field only (bounded, token-free) — the raw body is never included, and a
/// body that isn't a clean error message degrades to `"HTTP <status>"`.
///
/// `token` is the credential the request was made with: some provider APIs
/// echo it back inside error messages, so any occurrence is redacted from
/// the extracted detail before it can reach a log, audit row, or caller.
pub async fn check(
    response: reqwest::Response,
    token: &LinkedToken,
) -> Result<reqwest::Response, ProviderError> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    Err(match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            // A refused save surfaces the provider's own error text — the
            // same bounded, token-redacted extraction other errors get.
            ProviderError::unauthorized(safe_message(response, status, token).await)
        }
        StatusCode::NOT_FOUND => ProviderError::NotFound,
        StatusCode::TOO_MANY_REQUESTS => ProviderError::RateLimited,
        s => ProviderError::api(s.as_u16(), safe_message(response, s, token).await),
    })
}

/// Pull a bounded, token-free detail out of an error body: a `message` or
/// `error` string field from a JSON object, else a plain status phrase.
/// Any literal occurrence of `token` is replaced — a provider error that
/// quotes the sent credential must never surface it.
async fn safe_message(
    response: reqwest::Response,
    status: StatusCode,
    token: &LinkedToken,
) -> String {
    let body = response.text().await.unwrap_or_default();
    let msg = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| {
            v.get("message")
                .or_else(|| v.get("error"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    let secret = token.expose();
    if secret.is_empty() {
        msg
    } else {
        msg.replace(secret, "[redacted-token]")
    }
}

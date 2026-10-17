//! Plain data shared by every provider adapter.

use std::fmt;

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

/// One purchasable VPS plan, from the curated catalog or a live sync.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderPlan {
    /// Provider's own plan id (e.g. `s-2vcpu-4gb`, `cx32`).
    pub id: String,
    /// Display name.
    pub name: String,
    pub vcpus: u32,
    /// GiB of RAM.
    pub ram_gb: f32,
    /// GB of disk.
    pub disk_gb: u32,
    /// List price per month in USD — the lowest price across regions when
    /// the provider prices by location (display/compare price).
    pub price_monthly_usd: f64,
    /// Per-region USD list prices when the provider prices differently by
    /// location (e.g. Hetzner). Empty = uniform `price_monthly_usd`.
    /// `market.provision` quotes the region's own price on its approval
    /// line when present, falling back to `price_monthly_usd`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub price_by_region: std::collections::BTreeMap<String, f64>,
    /// Region ids this plan is available in (`ProviderRegion::id`).
    pub regions: Vec<String>,
}

/// A region a provider can provision into.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRegion {
    /// Provider's own region id (e.g. `fra1`, `fsn1`, `ewr`).
    pub id: String,
    pub name: String,
}

/// Everything needed to create one server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSpec {
    pub plan_id: String,
    /// Region id.
    pub region: String,
    /// Hostname / label.
    pub name: String,
    /// Public key material (`ssh-ed25519 AAAA… comment`). Uploaded to the
    /// provider by the adapter — key-only auth, never a password path.
    pub ssh_pubkey: String,
}

/// Result of `create`: the provider's server id, plus an IP once assigned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedServer {
    pub server_id: String,
    pub ip: Option<String>,
}

/// Provisioning state reported by `status`/`provider.wait`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerStatus {
    Pending,
    Active {
        ip: String,
    },
    /// Terminal failure; message is provider-reported and token-free.
    Failed(String),
}

/// One line of a provider's read-only "is my setup ready?" report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightItem {
    pub label: String,
    pub ok: bool,
    pub detail: String,
}

impl PreflightItem {
    pub fn new(label: impl Into<String>, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            ok,
            detail: detail.into(),
        }
    }
}

/// A resolved provider token, passed to adapters host-side.
///
/// This is secret material: `Debug` is redacted, and it must never be logged,
/// returned in a capability reply, hashed into audit rows, or written to a
/// table. The only legal consumer is the provider API call itself.
pub struct LinkedToken(pub SecretString);

impl LinkedToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(SecretString::from(token.into()))
    }

    /// The raw material — for authenticating provider API requests only.
    pub fn expose(&self) -> &str {
        self.0.expose_secret()
    }
}

impl fmt::Debug for LinkedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LinkedToken(REDACTED)")
    }
}

/// Longest error detail ever surfaced. Provider responses are capped far
/// below this so a misbehaving API can't smuggle large payloads (or tokens)
/// into logs/audit through an error message.
const MAX_ERROR_MESSAGE: usize = 200;

fn bounded(message: impl AsRef<str>) -> String {
    let message = message.as_ref();
    if message.chars().count() <= MAX_ERROR_MESSAGE {
        return message.to_owned();
    }
    let mut out: String = message.chars().take(MAX_ERROR_MESSAGE).collect();
    out.push('…');
    out
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// 401/403 — the linked token was rejected. `message` is the provider's
    /// own bounded, token-free error detail, surfaced so a refused
    /// `provider.link` can show it.
    #[error("provider rejected the token (unauthorized): {message}")]
    Unauthorized { message: String },
    /// 404.
    #[error("provider resource not found")]
    NotFound,
    /// 429.
    #[error("provider rate limited the request")]
    RateLimited,
    /// Any other non-success status. `message` is a bounded, token-free
    /// detail extracted by the adapter — never a raw response body.
    #[error("provider API error (status {status}): {message}")]
    Api { status: u16, message: String },
    /// DNS/TLS/connectivity failure.
    #[error("provider request failed: {0}")]
    Transport(String),
}

impl ProviderError {
    /// `Api` with a bounded message. Pass only known-safe detail (a provider
    /// error `message` field or a fixed string), never a raw response body.
    pub fn api(status: u16, message: impl AsRef<str>) -> Self {
        Self::Api {
            status,
            message: bounded(message),
        }
    }

    /// `Unauthorized` with a bounded, token-free provider detail.
    pub fn unauthorized(message: impl AsRef<str>) -> Self {
        Self::Unauthorized {
            message: bounded(message),
        }
    }

    /// `Transport` with a bounded message.
    pub fn transport(message: impl AsRef<str>) -> Self {
        Self::Transport(bounded(message))
    }
}

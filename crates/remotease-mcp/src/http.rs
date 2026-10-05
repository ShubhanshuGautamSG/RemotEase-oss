//! Streamable-HTTP transport for remote agent shells.
//!
//! A remote shell's spawned `ssh -tt -R 127.0.0.1:<fwd>:127.0.0.1:<api>`
//! gives the CLI on the box one loopback URL back into the platform:
//! `POST /mcp/<token>`. This module is what that URL resolves to — a
//! per-token [`StreamableHttpService`] whose `McpServer` sessions run every
//! capability as `Actor::Agent(<shell session id>)`, so audit attribution
//! is the shell's own id, never a forged or server-chosen one.
//!
//! The token is session-scoped: minted when the shell opens, revoked on
//! close/reap, and it is the only credential that ever crosses to the box.
//! Unknown or revoked tokens produce no service at all — the router
//! answers 404 and no `McpServer` is constructed.

use std::sync::Arc;

use dashmap::DashMap;
use remotease_inventory::Inventory;
use remotease_registry::Registry;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};

use crate::McpServer;
use crate::tokens::McpTokens;

/// The tower service behind one shell's `/mcp/{token}` URL. `Clone` hands
/// the router a per-request handle that shares the token's session manager.
pub type McpHttpService = StreamableHttpService<McpServer, LocalSessionManager>;

/// Token registry + per-token HTTP service cache backing the `/mcp/{token}`
/// surface. Clone is cheap (`Arc`-backed): the shell manager holds one
/// handle to mint/revoke on open/close while the web surface holds another
/// to resolve requests.
pub struct McpHttpTransport {
    inner: Arc<Inner>,
}

struct Inner {
    registry: Registry,
    inventory: Inventory,
    tokens: McpTokens,
    /// token → live service. Entries are evicted on revoke; an entry that
    /// outlives its token is unreachable anyway because `service`
    /// re-resolves the token on every request.
    services: DashMap<String, McpHttpService>,
}

impl Clone for McpHttpTransport {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl McpHttpTransport {
    pub fn new(registry: Registry, inventory: Inventory) -> Self {
        Self {
            inner: Arc::new(Inner {
                registry,
                inventory,
                tokens: McpTokens::new(),
                services: DashMap::new(),
            }),
        }
    }

    /// The shared token registry (mint/resolve/revoke) — the same state
    /// this transport resolves against.
    pub fn tokens(&self) -> McpTokens {
        self.inner.tokens.clone()
    }

    /// Mint the shell's session-scoped MCP token (see [`McpTokens::mint`]).
    pub fn mint(&self, shell_id: &str) -> String {
        self.inner.tokens.mint(shell_id)
    }

    /// token → the shell's agent session id (see [`McpTokens::resolve`]).
    pub fn resolve(&self, token: &str) -> Option<String> {
        self.inner.tokens.resolve(token)
    }

    /// Revoke `token` and drop its cached service — every later request
    /// 404s. Called when the shell closes or is reaped.
    pub fn revoke(&self, token: &str) -> bool {
        self.inner.services.remove(token);
        self.inner.tokens.revoke(token)
    }

    /// The HTTP service for `token`'s shell, lazily created on first
    /// request and shared afterward so MCP `Mcp-Session-Id` state survives
    /// across requests. `None` for unknown or revoked tokens — the caller
    /// answers 404 without touching an `McpServer`.
    pub fn service(&self, token: &str) -> Option<McpHttpService> {
        let session_id = self.inner.tokens.resolve(token)?;
        let service = self
            .inner
            .services
            .entry(token.to_string())
            .or_insert_with(|| {
                let registry = self.inner.registry.clone();
                let inventory = self.inner.inventory.clone();
                // Same `resolve` guarantee: a live token always has a
                // cancel flag; `cancelled()` on the orphan default is a
                // no-op only if the two maps ever diverged.
                let cancel = self.inner.tokens.cancel_for(token).unwrap_or_default();
                StreamableHttpService::new(
                    move || {
                        Ok(McpServer::for_session(
                            registry.clone(),
                            inventory.clone(),
                            session_id.clone(),
                        )
                        .with_cancel(cancel.clone()))
                    },
                    LocalSessionManager::default().into(),
                    // Defaults keep it loopback-shaped: allowed_hosts covers
                    // 127.0.0.1/localhost/::1 (any port — the -R forward's
                    // pick), no origin validation, legacy session mode.
                    StreamableHttpServerConfig::default(),
                )
            })
            .clone();
        Some(service)
    }
}

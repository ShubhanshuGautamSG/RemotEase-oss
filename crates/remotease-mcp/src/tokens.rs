//! Session-scoped MCP tokens for remote agent shells.
//!
//! A remote shell's bootstrap writes one token into the box's
//! `~/.remotease/mcp.json`, minted when the shell opens and revoked when it
//! closes. The token is the only credential the box ever holds — it is not
//! a platform credential, an SSH key, or a provider token. Host-side it
//! resolves to the shell's own agent session id, so every capability the
//! shell invokes through the transport is audited as
//! `agent:<shell session id>`.

use std::sync::Arc;

use dashmap::DashMap;
use tokio_util::sync::CancellationToken;

/// token → shell session id registry. Clone is cheap (shared `Arc` state):
/// the shell manager mints/revokes on one handle while the web surface
/// resolves on another.
#[derive(Clone, Default)]
pub struct McpTokens {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    by_token: DashMap<String, String>,
    /// shell session id → token, so a re-mint replaces (never stacks) the
    /// shell's live token.
    by_shell: DashMap<String, String>,
    /// token → cancellation flag handed to the request's MCP service:
    /// revoking the token fires it, which drops in-flight capability
    /// calls rather than letting a dead shell's request run on.
    cancels: DashMap<String, CancellationToken>,
}

impl McpTokens {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mint a fresh 128-bit random token for `shell_id`. Re-minting a shell
    /// kills its previous token — one live MCP URL per shell.
    pub fn mint(&self, shell_id: &str) -> String {
        if let Some((_, old)) = self.inner.by_shell.remove(shell_id) {
            self.inner.by_token.remove(&old);
            // The replaced token dies the same way revoke kills it —
            // in-flight calls it authorized are cancelled too.
            if let Some((_, cancel)) = self.inner.cancels.remove(&old) {
                cancel.cancel();
            }
        }
        let token = format!("{:032x}", u128::from_le_bytes(rand::random()));
        self.inner
            .by_token
            .insert(token.clone(), shell_id.to_string());
        self.inner
            .by_shell
            .insert(shell_id.to_string(), token.clone());
        self.inner
            .cancels
            .insert(token.clone(), CancellationToken::new());
        token
    }

    /// The cancellation flag tied to `token` — `None` for unknown or
    /// already-revoked tokens. Clone survives revocation; the service
    /// watches it to abort in-flight calls.
    pub fn cancel_for(&self, token: &str) -> Option<CancellationToken> {
        self.inner.cancels.get(token).map(|c| c.clone())
    }

    /// token → the shell's agent session id; `None` for unknown or revoked
    /// tokens.
    pub fn resolve(&self, token: &str) -> Option<String> {
        self.inner.by_token.get(token).map(|v| v.clone())
    }

    /// Drop `token` (and the shell's back-reference) and cancel any
    /// in-flight calls it authorized. Returns `true` when a live token
    /// was revoked, `false` when it was already gone.
    pub fn revoke(&self, token: &str) -> bool {
        let Some((_, shell_id)) = self.inner.by_token.remove(token) else {
            return false;
        };
        self.inner.by_shell.remove(&shell_id);
        if let Some((_, cancel)) = self.inner.cancels.remove(token) {
            cancel.cancel();
        }
        true
    }
}

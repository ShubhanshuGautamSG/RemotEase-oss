//! Per-VPS SSH connection pool. Connections are established lazily from the
//! inventory row (`ip`, `ssh_port`, `ssh_user`, credential refs, host-key pin)
//! and cached by vps id.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use remotease_inventory::{Inventory, InventoryError, Vps};
use remotease_secrets::{SecretStore, SecretsError};
use tokio::sync::Mutex;

use crate::client::{AuthMaterial, Connection, Timeouts};

/// Output of a remote command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("inventory error: {0}")]
    Inventory(#[from] InventoryError),
    #[error("secrets error: {0}")]
    Secrets(#[from] SecretsError),
    #[error("ssh transport error: {0}")]
    Russh(#[from] russh::Error),
    #[error("ssh key error: {0}")]
    Key(#[from] russh::keys::Error),
    #[error("ssh host key changed: expected {expected}, got {got}")]
    HostKeyChanged { expected: String, got: String },
    #[error("ssh authentication failed for user {user}")]
    AuthFailed { user: String },
    #[error("no usable credentials for vps {0}")]
    NoCredentials(i64),
    #[error("stored secret material is not valid for ssh use: {0}")]
    InvalidSecret(String),
    #[error("ssh protocol error: {0}")]
    Protocol(&'static str),
}

/// A cached connection plus the endpoint it was opened to — when the
/// inventory row's address changes the entry is stale and must reconnect.
struct Cached {
    addr: (IpAddr, u16),
    conn: Connection,
}

/// Connection cache shared by all `ssh.exec` callers. Clone-cheap to share
/// via `Arc`.
///
/// Each box has its own slot, so connecting to (or waiting on) a dead or
/// stealthy host never delays commands on any other box.
pub struct SshPool {
    secrets: Arc<SecretStore>,
    inventory: Inventory,
    conns: Mutex<HashMap<i64, Arc<Mutex<Option<Cached>>>>>,
    timeouts: Timeouts,
}

impl SshPool {
    pub fn new(secrets: Arc<SecretStore>, inventory: Inventory) -> Self {
        Self {
            secrets,
            inventory,
            conns: Mutex::new(HashMap::new()),
            timeouts: Timeouts::default(),
        }
    }

    /// Override the connection timeouts (tests; unusually slow links).
    pub fn with_timeouts(mut self, timeouts: Timeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    /// Run `cmd` on the VPS, using the cached connection when it is alive and
    /// still points at the inventory row's current address. A cached
    /// connection to a stale address (or a dead one) is re-established, which
    /// also re-runs the host-key pin check.
    pub async fn exec(&self, vps_id: i64, cmd: &str) -> Result<ExecOutput, SshError> {
        let vps = self.inventory.get_vps(vps_id).await?;
        let addr = (vps.ip, vps.ssh_port);
        let slot = self
            .conns
            .lock()
            .await
            .entry(vps_id)
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone();
        // Only this box's callers queue here.
        let mut cached = slot.lock().await;
        if cached
            .as_ref()
            .is_none_or(|c| c.conn.is_closed() || c.addr != addr)
        {
            *cached = None;
            let conn = self.connect(&vps).await?;
            *cached = Some(Cached { addr, conn });
        }
        let conn = &mut cached.as_mut().expect("connection just inserted").conn;
        match conn.exec(cmd).await {
            Ok(out) => Ok(out),
            Err(e) => {
                // A failed exec may have torn the session down; drop the
                // cached handle so the next call reconnects cleanly.
                *cached = None;
                Err(e)
            }
        }
    }

    /// Open a fresh second connection (bypassing the cache) and run a trivial
    /// probe. Used by hardening jobs to prove the new credentials work on a
    /// *separate* session before any lockout step is allowed to run.
    pub async fn verify_probe(&self, vps_id: i64) -> Result<(), SshError> {
        let vps = self.inventory.get_vps(vps_id).await?;
        let mut conn = self.connect(&vps).await?;
        conn.exec("true").await?;
        conn.disconnect().await;
        Ok(())
    }

    async fn connect(&self, vps: &Vps) -> Result<Connection, SshError> {
        let auth = self.auth_material(vps)?;
        let (conn, seen) = Connection::connect(
            (vps.ip.to_string(), vps.ssh_port),
            vps.host_key_fp.clone(),
            auth,
            &vps.ssh_user,
            &self.timeouts,
        )
        .await?;
        // Persist the verified key whenever the pin is new (first connect)
        // or the OpenSSH key line predates its capture — the material
        // stored is the same key `check_server_key` just verified against
        // the pin, so backfilling can never widen trust.
        if vps.host_key_fp.as_deref() != Some(seen.fp.as_str()) || vps.host_key.is_none() {
            tracing::info!(vps_id = vps.id, fp = %seen.fp, "recording pinned host key");
            self.inventory
                .set_host_key(vps.id, &seen.fp, Some(&seen.openssh))
                .await?;
        }
        Ok(conn)
    }

    /// Resolve credentials: key auth wins, password is the import fallback.
    /// This is the only place SSH material leaves the secrets store.
    fn auth_material(&self, vps: &Vps) -> Result<AuthMaterial, SshError> {
        if let Some(r) = &vps.key_ref {
            Ok(AuthMaterial::Key(self.secrets.resolve(r)?))
        } else if let Some(r) = &vps.password_ref {
            Ok(AuthMaterial::Password(self.secrets.resolve(r)?))
        } else {
            Err(SshError::NoCredentials(vps.id))
        }
    }
}

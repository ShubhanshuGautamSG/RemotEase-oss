//! Per-VPS SSH connection pool. Connections are established lazily from the
//! inventory row (`ip`, `ssh_port`, `ssh_user`, credential refs, host-key pin)
//! and cached by `(vps id, os user)` — each OS user targeted on a box gets
//! its own cached session, resolved either to its own credential (direct) or
//! to the box's orchestration identity wrapped in `sudo -u` (fallback).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use remotease_inventory::{Inventory, InventoryError, Vps};
use remotease_secrets::{SecretStore, SecretsError};
use tokio::sync::Mutex;

use crate::client::{AuthMaterial, Connection, Timeouts};

/// How a requested `(vps_id, os_user)` pair resolves to an actual SSH login.
enum Identity {
    /// Connect directly as `login_user` — either the box's own `ssh_user`
    /// or an OS user with its own row in `vps_user_credentials`.
    Direct {
        login_user: String,
        auth: AuthMaterial,
    },
    /// Connect as the orchestration identity (`login_user`, the box's
    /// `ssh_user`) and wrap the command in `sudo -u <target_user>`.
    SudoFallback {
        login_user: String,
        auth: AuthMaterial,
        target_user: String,
    },
}

/// Quote `s` for safe interpolation into a POSIX shell command: wrap in
/// single quotes, escaping any single quote in `s` as `'\''`.
fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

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

/// One cache slot's shared, lazily-filled handle.
type CachedSlot = Arc<Mutex<Option<Cached>>>;

/// Connection cache shared by all `ssh.exec` callers. Clone-cheap to share
/// via `Arc`.
///
/// Each `(vps_id, os_user)` pair has its own slot, so connecting to (or
/// waiting on) a dead or stealthy host never delays commands for any
/// other box or user.
pub struct SshPool {
    secrets: Arc<SecretStore>,
    inventory: Inventory,
    conns: Mutex<HashMap<(i64, String), CachedSlot>>,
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

    /// Run `cmd` on the VPS as its orchestration identity (`ssh_user`) —
    /// today's exact behavior, unchanged. Equivalent to
    /// `exec_as(vps_id, &vps.ssh_user, cmd)`.
    pub async fn exec(&self, vps_id: i64, cmd: &str) -> Result<ExecOutput, SshError> {
        let vps = self.inventory.get_vps(vps_id).await?;
        self.exec_as(vps_id, &vps.ssh_user, cmd).await
    }

    /// Run `cmd` on the VPS as `os_user`, using the cached connection for
    /// `(vps_id, os_user)` when it is alive and still points at the
    /// inventory row's current address. A cached connection to a stale
    /// address (or a dead one) is re-established, which also re-runs the
    /// host-key pin check.
    ///
    /// `os_user` resolves to a direct login when it is the box's own
    /// `ssh_user` or has its own row in `vps_user_credentials`; otherwise
    /// the command is wrapped in `sudo -u <os_user>` and run via the
    /// orchestration identity.
    pub async fn exec_as(
        &self,
        vps_id: i64,
        os_user: &str,
        cmd: &str,
    ) -> Result<ExecOutput, SshError> {
        self.run_as(vps_id, os_user, cmd, None).await
    }

    /// [`exec`](Self::exec) that also writes `stdin` to the command. Use it
    /// for credentials: a command line is visible to other users on the box
    /// through the process list, stdin is not.
    pub async fn exec_with_stdin(
        &self,
        vps_id: i64,
        cmd: &str,
        stdin: &[u8],
    ) -> Result<ExecOutput, SshError> {
        let vps = self.inventory.get_vps(vps_id).await?;
        self.run_as(vps_id, &vps.ssh_user, cmd, Some(stdin)).await
    }

    async fn run_as(
        &self,
        vps_id: i64,
        os_user: &str,
        cmd: &str,
        stdin: Option<&[u8]>,
    ) -> Result<ExecOutput, SshError> {
        let vps = self.inventory.get_vps(vps_id).await?;
        let addr = (vps.ip, vps.ssh_port);
        let (login_user, auth, wrapped_cmd) = match self.resolve_identity(&vps, os_user).await? {
            Identity::Direct { login_user, auth } => (login_user, auth, cmd.to_string()),
            Identity::SudoFallback {
                login_user,
                auth,
                target_user,
            } => {
                let wrapped = format!(
                    "sudo -u {} -H bash -c {}",
                    shell_quote(&target_user),
                    shell_quote(cmd)
                );
                (login_user, auth, wrapped)
            }
        };
        let slot = self
            .conns
            .lock()
            .await
            .entry((vps_id, os_user.to_string()))
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone();
        // Only this (vps, os_user) pair's callers queue here.
        let mut cached = slot.lock().await;
        if cached
            .as_ref()
            .is_none_or(|c| c.conn.is_closed() || c.addr != addr)
        {
            *cached = None;
            let conn = self.connect_as(&vps, &login_user, auth).await?;
            *cached = Some(Cached { addr, conn });
        }
        let conn = &mut cached.as_mut().expect("connection just inserted").conn;
        match conn.exec(&wrapped_cmd, stdin).await {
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
        let auth = self.auth_material(&vps)?;
        let mut conn = self.connect_as(&vps, &vps.ssh_user, auth).await?;
        conn.exec("true", None).await?;
        conn.disconnect().await;
        Ok(())
    }

    /// Resolve `os_user` on `vps` to an [`Identity`]: direct login when it
    /// is the box's own `ssh_user` or has its own `vps_user_credentials`
    /// row, otherwise a `sudo -u` fallback via the orchestration identity.
    async fn resolve_identity(&self, vps: &Vps, os_user: &str) -> Result<Identity, SshError> {
        if os_user == vps.ssh_user {
            return Ok(Identity::Direct {
                login_user: os_user.to_string(),
                auth: self.auth_material(vps)?,
            });
        }
        if let Some(cred) = self.inventory.get_user_credential(vps.id, os_user).await? {
            let auth = if let Some(r) = &cred.key_ref {
                AuthMaterial::Key(self.secrets.resolve(r)?)
            } else if let Some(r) = &cred.password_ref {
                AuthMaterial::Password(self.secrets.resolve(r)?)
            } else {
                return Err(SshError::NoCredentials(vps.id));
            };
            return Ok(Identity::Direct {
                login_user: os_user.to_string(),
                auth,
            });
        }
        Ok(Identity::SudoFallback {
            login_user: vps.ssh_user.clone(),
            auth: self.auth_material(vps)?,
            target_user: os_user.to_string(),
        })
    }

    async fn connect_as(
        &self,
        vps: &Vps,
        login_user: &str,
        auth: AuthMaterial,
    ) -> Result<Connection, SshError> {
        let (conn, seen) = Connection::connect(
            (vps.ip.to_string(), vps.ssh_port),
            vps.host_key_fp.clone(),
            auth,
            login_user,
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

    /// Resolve the box-level (orchestration) credentials: key auth wins,
    /// password is the import fallback. This is the only place SSH material
    /// leaves the secrets store for the `ssh_user` identity.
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

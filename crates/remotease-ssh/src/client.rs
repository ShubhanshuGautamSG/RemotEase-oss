//! russh client machinery: connection setup, host-key verification, and
//! exec channel handling for [`crate::SshPool`].

use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client;
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, decode_secret_key};
use russh::{ChannelMsg, Disconnect};
use zeroize::Zeroizing;

use crate::pool::{ExecOutput, SshError};

/// Credentials resolved from the secrets store for one connection attempt.
/// Material is zeroized on drop and never logged.
pub(crate) enum AuthMaterial {
    /// OpenSSH PEM private key bytes (post-hardening auth).
    Key(Zeroizing<Vec<u8>>),
    /// Password bytes (import / first-login auth).
    Password(Zeroizing<Vec<u8>>),
}

/// Client handler enforcing the platform's host-key pinning rule: the
/// fingerprint the server presents is compared against the pin recorded in
/// inventory. A mismatch is surfaced as [`SshError::HostKeyChanged`]; on the
/// first connection (`expected == None`) the seen fingerprint is recorded for
/// the caller to pin.
pub(crate) struct ClientHandler {
    expected: Option<String>,
    seen: Arc<Mutex<Option<String>>>,
}

impl client::Handler for ClientHandler {
    type Error = SshError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let got = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        match &self.expected {
            Some(expected) if *expected != got => Err(SshError::HostKeyChanged {
                expected: expected.clone(),
                got,
            }),
            _ => {
                *self.seen.lock().expect("host-key mutex poisoned") = Some(got);
                Ok(true)
            }
        }
    }
}

/// One authenticated SSH connection.
pub(crate) struct Connection {
    handle: client::Handle<ClientHandler>,
}

impl Connection {
    /// Open a TCP connection, verify/pin the host key, and authenticate.
    ///
    /// `expected_fp` is the pin stored in inventory (`None` on first connect);
    /// on success, if nothing was pinned, the accepted fingerprint is returned
    /// so the caller can persist it.
    pub(crate) async fn connect(
        addr: (String, u16),
        expected_fp: Option<String>,
        auth: AuthMaterial,
        user: &str,
    ) -> Result<(Self, Option<String>), SshError> {
        let seen = Arc::new(Mutex::new(None));
        let handler = ClientHandler {
            expected: expected_fp.clone(),
            seen: seen.clone(),
        };
        let config = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(60)),
            nodelay: true,
            ..Default::default()
        });
        // Dead/stealthy hosts would otherwise hang `connect` on the TCP
        // SYN until OS timeout — cap the whole handshake at 15s.
        let mut handle = tokio::time::timeout(
            Duration::from_secs(15),
            client::connect(config, addr, handler),
        )
        .await
        .map_err(|_| SshError::Protocol("connect timed out"))??;
        let new_pin = if expected_fp.is_none() {
            Some(
                seen.lock()
                    .expect("host-key mutex poisoned")
                    .clone()
                    .ok_or(SshError::Protocol("server key check did not run"))?,
            )
        } else {
            None
        };
        authenticate(&mut handle, user, auth).await?;
        Ok((Self { handle }, new_pin))
    }

    /// Run `cmd` on a fresh session channel and collect its output.
    pub(crate) async fn exec(&mut self, cmd: &str) -> Result<ExecOutput, SshError> {
        let mut channel = self.handle.channel_open_session().await?;
        channel.exec(true, cmd).await?;
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut exit = None;
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => stdout.push_str(&String::from_utf8_lossy(&data)),
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    stderr.push_str(&String::from_utf8_lossy(&data));
                }
                ChannelMsg::ExitStatus { exit_status } => exit = Some(exit_status),
                _ => {}
            }
        }
        let exit = exit.ok_or(SshError::Protocol("channel closed before exit-status"))?;
        Ok(ExecOutput {
            stdout,
            stderr,
            exit,
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    pub(crate) async fn disconnect(self) {
        let _ = self
            .handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
    }
}

async fn authenticate(
    handle: &mut client::Handle<ClientHandler>,
    user: &str,
    auth: AuthMaterial,
) -> Result<(), SshError> {
    let result = match auth {
        AuthMaterial::Key(pem) => {
            let text = std::str::from_utf8(&pem)
                .map_err(|e| SshError::InvalidSecret(format!("key material is not utf-8: {e}")))?;
            let key = decode_secret_key(text, None)?;
            let hash_alg = handle.best_supported_rsa_hash().await?.flatten();
            handle
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg))
                .await?
        }
        AuthMaterial::Password(pw) => {
            let password = std::str::from_utf8(&pw).map_err(|e| {
                SshError::InvalidSecret(format!("password material is not utf-8: {e}"))
            })?;
            handle.authenticate_password(user, password).await?
        }
    };
    if !result.success() {
        return Err(SshError::AuthFailed {
            user: user.to_string(),
        });
    }
    Ok(())
}

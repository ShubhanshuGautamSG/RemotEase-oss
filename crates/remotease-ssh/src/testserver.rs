//! In-process russh server for tests. Accepts one known password and one
//! known public key, and executes a tiny allowlist of commands
//! (`echo`, `uname`, `true`, `false`, `cat`) so tests never touch a real
//! network or a real sshd. Other crates (e.g. the `vps` app's harden tests) drive the
//! same server.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::keys::{Algorithm, HashAlg, PrivateKey};
use russh::server::{self, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use tokio::net::TcpListener;

/// `(exit code, stdout, stderr)` an exec produces on a scripted server.
pub type ExecResult = (u32, String, String);

/// The exec behavior of a scripted server: `(command, prior_commands)` →
/// result. `prior_commands` is every command the box already executed — the
/// fake's shell state (e.g. `id` fails until a `useradd` ran).
pub type ExecScript = Arc<dyn Fn(&str, &[String]) -> ExecResult + Send + Sync>;

/// A running in-process SSH server on `127.0.0.1` with an ephemeral port.
pub struct TestServer {
    /// Address the server is listening on.
    pub addr: SocketAddr,
    /// `SHA256:…` fingerprint of the server's host key — what the pool pins.
    pub host_key_fp: String,
    /// Password accepted by `auth_password`.
    pub password: String,
    client_key: PrivateKey,
    executed: Arc<Mutex<Vec<String>>>,
    stdin: Arc<Mutex<Vec<String>>>,
    _handle: server::RunningServerHandle,
}

enum ExecMode {
    /// The built-in `true`/`false`/`echo`/`uname` allowlist.
    Allowlist,
    /// Fully scripted exec; pubkey auth is governed by `accept_any_pubkey`.
    Scripted {
        accept_any_pubkey: bool,
        script: ExecScript,
    },
}

struct ServerCfg {
    password: String,
    authorized_fp: russh::keys::ssh_key::Fingerprint,
    exec: ExecMode,
    executed: Arc<Mutex<Vec<String>>>,
    stdin: Arc<Mutex<Vec<String>>>,
}

impl TestServer {
    /// Start a server with freshly generated host and client keys.
    pub async fn start() -> Self {
        let mut rng = rand::rng();
        let host_key = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("host keygen");
        let client_key = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("client keygen");
        Self::start_with(host_key, client_key, "remotease-test-password").await
    }

    /// Start a server with explicit keys; a different `host_key` on the same
    /// inventory entry simulates a host-key change.
    pub async fn start_with(host_key: PrivateKey, client_key: PrivateKey, password: &str) -> Self {
        Self::start_with_mode(host_key, client_key, password, ExecMode::Allowlist).await
    }

    /// Start a server whose exec behavior is fully scripted. `script`
    /// receives each command plus the history of commands already executed
    /// on the box, letting tests model shell state (probes that only succeed
    /// after their mutating step ran).
    ///
    /// `accept_any_pubkey` controls pubkey auth: `true` simulates a box that
    /// accepted the installed key (post-`install_pubkey` logins work);
    /// `false` simulates one that did not, so `verify_probe` fails.
    pub async fn start_scripted(
        password: &str,
        accept_any_pubkey: bool,
        script: impl Fn(&str, &[String]) -> ExecResult + Send + Sync + 'static,
    ) -> Self {
        let mut rng = rand::rng();
        let host_key = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("host keygen");
        let client_key = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("client keygen");
        Self::start_with_mode(
            host_key,
            client_key,
            password,
            ExecMode::Scripted {
                accept_any_pubkey,
                script: Arc::new(script),
            },
        )
        .await
    }

    /// Every command the server has executed, in order.
    pub fn executed_commands(&self) -> Vec<String> {
        self.executed
            .lock()
            .expect("executed lock poisoned")
            .clone()
    }

    /// The stdin of every command that reads it (see [`reads_stdin`]).
    pub fn received_stdin(&self) -> Vec<String> {
        self.stdin.lock().expect("stdin lock poisoned").clone()
    }

    async fn start_with_mode(
        host_key: PrivateKey,
        client_key: PrivateKey,
        password: &str,
        exec: ExecMode,
    ) -> Self {
        let host_key_fp = host_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        let authorized_fp = client_key.public_key().fingerprint(HashAlg::Sha256);
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        let config = Arc::new(server::Config {
            keys: vec![host_key],
            // Keep auth rejection fast so tests stay quick.
            auth_rejection_time: Duration::from_millis(1),
            auth_rejection_time_initial: Some(Duration::from_millis(0)),
            ..Default::default()
        });
        let executed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stdin: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mut factory = Factory {
            cfg: Arc::new(ServerCfg {
                password: password.to_string(),
                authorized_fp,
                exec,
                executed: executed.clone(),
                stdin: stdin.clone(),
            }),
        };
        // `run_on_socket` borrows the factory and listener, so build it inside
        // the task and pass the shutdown handle back out.
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let running = factory.run_on_socket(config, &listener);
            let _ = tx.send(running.handle());
            let _ = running.await;
        });
        let handle = rx.await.expect("test server startup");
        Self {
            addr,
            host_key_fp,
            password: password.to_string(),
            client_key,
            executed,
            stdin,
            _handle: handle,
        }
    }

    /// OpenSSH PEM of the client key the server accepts — stash this in the
    /// secrets store as the VPS `key_ref` material.
    pub fn client_key_pem(&self) -> String {
        self.client_key
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .expect("encode client key")
            .to_string()
    }
}

struct Factory {
    cfg: Arc<ServerCfg>,
}

impl server::Server for Factory {
    type Handler = SessionHandler;

    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        SessionHandler {
            cfg: self.cfg.clone(),
            awaiting_stdin: HashMap::new(),
        }
    }
}

struct SessionHandler {
    cfg: Arc<ServerCfg>,
    /// Commands that finish only once their stdin reaches EOF.
    awaiting_stdin: HashMap<ChannelId, (String, Vec<u8>)>,
}

/// Which commands consume stdin. Everything else finishes straight away.
fn reads_stdin(cmd: &str) -> bool {
    cmd == "cat" || cmd.contains("--with-token")
}

impl server::Handler for SessionHandler {
    type Error = russh::Error;

    async fn auth_password(
        &mut self,
        _user: &str,
        password: &str,
    ) -> Result<server::Auth, Self::Error> {
        if password == self.cfg.password {
            Ok(server::Auth::Accept)
        } else {
            Ok(server::Auth::reject())
        }
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<server::Auth, Self::Error> {
        let accepted = key.public_key.fingerprint(HashAlg::Sha256) == self.cfg.authorized_fp
            || matches!(
                self.cfg.exec,
                ExecMode::Scripted {
                    accept_any_pubkey: true,
                    ..
                }
            );
        if accepted {
            Ok(server::Auth::Accept)
        } else {
            Ok(server::Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        session.channel_success(channel)?;
        // `sleep <ms>`: finish later from a spawned task, so the session
        // loop keeps answering keepalives while the "command" is silent.
        if let Some(ms) = cmd
            .strip_prefix("sleep ")
            .and_then(|m| m.parse::<u64>().ok())
        {
            self.cfg
                .executed
                .lock()
                .expect("executed lock poisoned")
                .push(cmd.clone());
            let handle = session.handle();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                let _ = handle.data(channel, b"woke\n".to_vec()).await;
                let _ = handle.exit_status_request(channel, 0).await;
                let _ = handle.eof(channel).await;
                let _ = handle.close(channel).await;
            });
            return Ok(());
        }
        if reads_stdin(&cmd) {
            self.awaiting_stdin.insert(channel, (cmd, Vec::new()));
            return Ok(());
        }
        self.finish(channel, &cmd, None, session)
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some((_, buf)) = self.awaiting_stdin.get_mut(&channel) {
            buf.extend_from_slice(data);
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some((cmd, buf)) = self.awaiting_stdin.remove(&channel) else {
            return Ok(());
        };
        self.cfg
            .stdin
            .lock()
            .expect("stdin lock poisoned")
            .push(String::from_utf8_lossy(&buf).into_owned());
        self.finish(channel, &cmd, Some(buf), session)
    }
}

impl SessionHandler {
    /// Run `cmd`, send its output and exit status, and close the channel.
    fn finish(
        &mut self,
        channel: ChannelId,
        cmd: &str,
        stdin: Option<Vec<u8>>,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let (code, mut stdout, stderr) = self.run_command(cmd);
        if let Some(stdin) = stdin
            && cmd == "cat"
            && matches!(self.cfg.exec, ExecMode::Allowlist)
        {
            stdout = stdin;
        }
        if !stdout.is_empty() {
            session.data(channel, stdout)?;
        }
        if !stderr.is_empty() {
            session.extended_data(channel, 1, stderr)?;
        }
        session.exit_status_request(channel, code)?;
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }
}

impl SessionHandler {
    /// Record `cmd` in the executed log, then produce its result — from the
    /// script in scripted mode (with the pre-command history as its state),
    /// or the built-in allowlist otherwise.
    fn run_command(&self, cmd: &str) -> (u32, Vec<u8>, Vec<u8>) {
        let prior = {
            let mut log = self.cfg.executed.lock().expect("executed lock poisoned");
            let prior = log.clone();
            log.push(cmd.to_string());
            prior
        };
        match &self.cfg.exec {
            ExecMode::Allowlist => run_allowlisted(cmd),
            ExecMode::Scripted { script, .. } => {
                let (code, stdout, stderr) = script(cmd, &prior);
                (code, stdout.into_bytes(), stderr.into_bytes())
            }
        }
    }
}

/// Tiny command allowlist: enough for exec, verify probes, and future
/// hardening recipes to round-trip deterministically.
fn run_allowlisted(cmd: &str) -> (u32, Vec<u8>, Vec<u8>) {
    match cmd {
        // `cat`'s output is its stdin, filled in by the caller.
        "true" | "cat" => (0, Vec::new(), Vec::new()),
        "false" => (1, Vec::new(), Vec::new()),
        "echo" => (0, b"\n".to_vec(), Vec::new()),
        c if c.starts_with("echo ") => (0, format!("{}\n", &c[5..]).into_bytes(), Vec::new()),
        "uname" | "uname -sm" => (0, b"Linux x86_64\n".to_vec(), Vec::new()),
        other => (
            127,
            Vec::new(),
            format!("remotease-testserver: command not allowed: {other}\n").into_bytes(),
        ),
    }
}

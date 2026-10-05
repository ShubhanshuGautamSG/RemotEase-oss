//! `ssh.forward` / `ssh.forward_stop` — managed local port-forwards
//! (`127.0.0.1:L → box:R`) spawned through the host's own `ssh` binary.
//!
//! A forward is process-local state keyed by `(vps_id, remote_port)` in a
//! [`ForwardManager`]. The child runs `ssh -N -L` with the managed
//! keyfile materialized by the `sys.keyfile.write` path — key material
//! never reaches the caller, the reply, or a log line; the child's stderr
//! is drained to `tracing` (path-bearing lines only, never secrets).
//!
//! The loopback tunnel is not destructive and not long-running from the
//! caller's view: it opens instantly and keeps running in the background
//! — so neither cap carries `destructive`/`long_running` flags. This is
//! deliberately unlike `provider.create`/`provider.delete`, which mutate
//! remote state and must live inside approval-gated jobs.

use std::future::Future;
use std::io;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use dashmap::DashMap;
use remotease_inventory::InventoryError;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use remotease_ssh::SshPool;
use serde_json::{Value, json};
use tokio::process::Command;

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn invalid(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::InvalidInput(msg.into())
}

/// Hard bound on concurrently open forwards — a runaway caller can hold
/// at most this many ssh children.
pub const MAX_FORWARDS: usize = 64;

/// Everything needed to run one `ssh -N -L` child. `vps_id` is
/// bookkeeping (map key, logs); the rest lands verbatim in argv — fields
/// reaching the wire must already be validated/canonical (the capability
/// checks `ssh_user`; `host` is a parsed `IpAddr` display string).
#[derive(Debug, Clone)]
pub struct ForwardSpec {
    pub vps_id: i64,
    /// Managed keyfile path (0600, under `~/.remotease/keys/`).
    pub keyfile: PathBuf,
    pub user: String,
    pub host: String,
    /// Managed known_hosts file pinning the box's host key — verified
    /// against inventory, never TOFU'd.
    pub known_hosts: PathBuf,
    /// Remote SSH port the box's sshd listens on.
    pub port: u16,
    /// Loopback port to bind locally; `0` allocates an ephemeral one.
    pub local_port: u16,
    /// Box-side port the tunnel reaches (`127.0.0.1:remote_port` there).
    pub remote_port: u16,
}

/// The exact argv [`SystemForwardSpawner`] runs. Every field is a
/// discrete argument — nothing is ever concatenated into a shell string.
/// Host-key checking is strict against the managed known_hosts file:
/// the tunnel refuses a rotated/MITM key exactly like `ssh.exec` does,
/// and the user's own `~/.ssh/known_hosts` is ignored so a stale entry
/// there can neither weaken nor break the pin. `-F /dev/null` drops the
/// user's `~/.ssh/config` entirely — a stray `Host`/`ProxyJump`/`LocalForward`
/// rule can neither redirect the tunnel nor shadow the `-o` flags here,
/// and `BatchMode=yes` turns any leftover interactive prompt into a
/// fast failure instead of a hung child. `ExitOnForwardFailure=yes`
/// turns a lost local bind into a dead child the next `open` respawns.
pub fn forward_argv(spec: &ForwardSpec) -> Vec<String> {
    vec![
        "ssh".to_string(),
        "-F".to_string(),
        "/dev/null".to_string(),
        "-i".to_string(),
        spec.keyfile.display().to_string(),
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        "StrictHostKeyChecking=yes".to_string(),
        "-o".to_string(),
        format!("UserKnownHostsFile={}", spec.known_hosts.display()),
        "-o".to_string(),
        "GlobalKnownHostsFile=/dev/null".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
        "-o".to_string(),
        "ServerAliveInterval=30".to_string(),
        "-N".to_string(),
        "-L".to_string(),
        format!(
            "127.0.0.1:{}:127.0.0.1:{}",
            spec.local_port, spec.remote_port
        ),
        "-p".to_string(),
        spec.port.to_string(),
        format!("{}@{}", spec.user, spec.host),
    ]
}

/// A spawned forward child — the seam tests drive instead of real `ssh`.
pub trait ForwardChild: Send + Sync {
    /// `Ok(None)` while running; `Some(status)` once exited.
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
    /// Best-effort kill; never blocks on reaping.
    fn kill(&mut self) -> io::Result<()>;
}

/// Process factory behind [`ForwardManager`]. `ssh.forward` never calls
/// `Command` directly — tests and e2e rigs inject a scripted spawner.
pub trait ForwardSpawner: Send + Sync {
    fn spawn(&self, spec: &ForwardSpec) -> io::Result<Box<dyn ForwardChild>>;

    /// Wait until the spawned child is actually serving
    /// `spec.local_port` — `open` must never hand out a URL for a tunnel
    /// that died during auth or never bound its listener. An early
    /// child exit or a startup timeout is an error.
    fn wait_ready<'a>(
        &'a self,
        spec: &'a ForwardSpec,
        child: &'a mut dyn ForwardChild,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;
}

/// Spawns real `ssh` children via `tokio::process::Command`. The child's
/// stderr is piped to a drainer task that forwards lines to `tracing` —
/// never to secrets — and the child is `kill_on_drop` so a dropped handle
/// (shutdown, map clear) never orphans a tunnel.
pub struct SystemForwardSpawner;

struct TokioChild(tokio::process::Child);

impl ForwardChild for TokioChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.0.try_wait()
    }

    fn kill(&mut self) -> io::Result<()> {
        // `start_kill` signals without awaiting; the tokio reaper (plus
        // `kill_on_drop` on handle drop) collects the zombie.
        self.0.start_kill()
    }
}

/// How long `open` waits for a freshly spawned ssh to bind its local
/// listener before declaring the start failed.
const READY_TIMEOUT: Duration = Duration::from_secs(10);

impl ForwardSpawner for SystemForwardSpawner {
    fn spawn(&self, spec: &ForwardSpec) -> io::Result<Box<dyn ForwardChild>> {
        let argv = forward_argv(spec);
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;
        if let Some(stderr) = child.stderr.take() {
            let vps_id = spec.vps_id;
            let remote_port = spec.remote_port;
            let local_port = spec.local_port;
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(
                        vps_id,
                        local_port,
                        remote_port,
                        %line,
                        "ssh forward stderr"
                    );
                }
            });
        }
        Ok(Box::new(TokioChild(child)))
    }

    fn wait_ready<'a>(
        &'a self,
        spec: &'a ForwardSpec,
        child: &'a mut dyn ForwardChild,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let deadline = std::time::Instant::now() + READY_TIMEOUT;
            loop {
                match child.try_wait() {
                    Ok(None) => {}
                    Ok(Some(status)) => {
                        return Err(io::Error::other(format!(
                            "ssh forward exited during startup ({status})"
                        )));
                    }
                    Err(e) => return Err(e),
                }
                // The tunnel is up when something answers on the bound
                // loopback port — ssh itself is the only thing that
                // could be listening there just now.
                match tokio::time::timeout(
                    Duration::from_millis(250),
                    tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, spec.local_port)),
                )
                .await
                {
                    Ok(Ok(_stream)) => return Ok(()),
                    Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {}
                    Ok(Err(_)) => return Ok(()),
                    Err(_) => {}
                }
                if std::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "ssh forward did not bind 127.0.0.1:{} within {READY_TIMEOUT:?}",
                            spec.local_port
                        ),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    }
}

struct ForwardHandle {
    local_port: u16,
    child: Box<dyn ForwardChild>,
}

/// One forward's public state for [`ForwardManager::list`].
#[derive(Debug, Clone)]
pub struct ForwardInfo {
    pub vps_id: i64,
    pub remote_port: u16,
    pub local_port: u16,
}

/// Registry of live forwards: one per `(vps_id, remote_port)`, bounded by
/// [`MAX_FORWARDS`]. `open` reuses a live child and respawns a dead one
/// once — it never stacks a second child on the same key.
pub struct ForwardManager {
    spawner: Arc<dyn ForwardSpawner>,
    map: DashMap<(i64, u16), ForwardHandle>,
    /// Serializes `open` so the limit check and insert stay atomic
    /// (DashMap can't pair `len` with `entry` without deadlock).
    open_lock: tokio::sync::Mutex<()>,
}

impl ForwardManager {
    pub fn new(spawner: Arc<dyn ForwardSpawner>) -> Self {
        Self {
            spawner,
            map: DashMap::new(),
            open_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Open (or reuse) the forward for `spec`'s `(vps_id, remote_port)`,
    /// returning the bound local port. A live child is returned as-is;
    /// a dead one is respawned once on the same port so callers keep
    /// their URL.
    pub async fn open(&self, spec: &ForwardSpec) -> Result<u16, CapabilityError> {
        let _open = self.open_lock.lock().await;
        let key = (spec.vps_id, spec.remote_port);

        if let Some(mut entry) = self.map.get_mut(&key) {
            let local_port = entry.local_port;
            if !matches!(entry.child.try_wait(), Ok(None)) {
                // Exited or errored child: respawn once on the same port.
                let mut respawn = spec.clone();
                respawn.local_port = local_port;
                let mut child = self
                    .spawner
                    .spawn(&respawn)
                    .map_err(|e| internal(format!("respawning ssh forward: {e}")))?;
                self.spawner
                    .wait_ready(&respawn, &mut *child)
                    .await
                    .map_err(|e| {
                        let _ = child.kill();
                        internal(format!("ssh forward failed to come up: {e}"))
                    })?;
                entry.child = child;
            }
            return Ok(local_port);
        }

        // Dead children hold no tunnel — drop their entries so they
        // neither count toward the limit nor wait on a same-key reopen.
        self.reap_dead();
        if self.map.len() >= MAX_FORWARDS {
            return Err(CapabilityError::PermissionDenied(format!(
                "forward limit reached ({MAX_FORWARDS})"
            )));
        }

        let mut bound = spec.clone();
        if bound.local_port == 0 {
            // Reserve an ephemeral loopback port, then release it for the
            // child's own bind. The gap is a race `ExitOnForwardFailure`
            // makes visible — a lost bind surfaces as a dead child the
            // next `open` respawns.
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .map_err(|e| internal(format!("allocating local port: {e}")))?;
            bound.local_port = listener
                .local_addr()
                .map_err(|e| internal(format!("allocating local port: {e}")))?
                .port();
        }

        let mut child = self
            .spawner
            .spawn(&bound)
            .map_err(|e| internal(format!("spawning ssh forward: {e}")))?;
        // Never hand out a URL for a tunnel that isn't actually serving
        // — a spawn that dies on auth or never binds errors here while
        // the map still holds nothing for `key`.
        self.spawner
            .wait_ready(&bound, &mut *child)
            .await
            .map_err(|e| {
                let _ = child.kill();
                internal(format!("ssh forward failed to come up: {e}"))
            })?;
        self.map.insert(
            key,
            ForwardHandle {
                local_port: bound.local_port,
                child,
            },
        );
        Ok(bound.local_port)
    }

    /// The forward for `(vps_id, remote_port)` while its child is
    /// alive — the zero-side-effect read status callers take: no
    /// keyfile write, no spawn, no respawn. A dead child reports as
    /// absent (its port serves nothing); the entry stays for `open`
    /// to respawn.
    pub async fn get(&self, vps_id: i64, remote_port: u16) -> Option<ForwardInfo> {
        let mut entry = self.map.get_mut(&(vps_id, remote_port))?;
        match entry.child.try_wait() {
            Ok(None) => Some(ForwardInfo {
                vps_id,
                remote_port,
                local_port: entry.local_port,
            }),
            _ => None,
        }
    }

    /// Kill the forward for `(vps_id, remote_port)`. `false` when absent.
    /// Takes `open`'s lock so a stop that already returned can never be
    /// overtaken by a still-inserting open.
    pub async fn stop(&self, vps_id: i64, remote_port: u16) -> bool {
        let _open = self.open_lock.lock().await;
        self.stop_locked(vps_id, remote_port).await
    }

    /// The lock-free heart of `stop` — every caller (`stop`, `stop_vps`,
    /// `stop_all`) serializes through `open_lock` first.
    async fn stop_locked(&self, vps_id: i64, remote_port: u16) -> bool {
        if let Some((_, mut handle)) = self.map.remove(&(vps_id, remote_port)) {
            if let Err(e) = handle.child.kill() {
                tracing::warn!(vps_id, remote_port, "forward kill failed: {e}");
            }
            true
        } else {
            false
        }
    }

    /// Kill every forward owned by `vps_id`; returns the count stopped.
    /// One `open_lock` hold covers enumeration plus every removal — an
    /// in-flight open finishes (or waits) before any key is read, so a
    /// completed `stop_vps` leaves no tunnel behind.
    pub async fn stop_vps(&self, vps_id: i64) -> usize {
        let _open = self.open_lock.lock().await;
        let keys: Vec<(i64, u16)> = self
            .map
            .iter()
            .filter(|e| e.key().0 == vps_id)
            .map(|e| *e.key())
            .collect();
        let mut stopped = 0;
        for (id, port) in keys {
            if self.stop_locked(id, port).await {
                stopped += 1;
            }
        }
        stopped
    }

    /// Drop map entries whose child has exited. Called under `open`'s
    /// lock (the only inserter), so a just-respawned live child can
    /// never be swept: the map entry a respawn replaced reports live.
    /// A dropped handle's `kill_on_drop` collects the real process.
    fn reap_dead(&self) {
        self.map
            .retain(|_, h| matches!(h.child.try_wait(), Ok(None)));
    }

    /// Kill every forward — the graceful-shutdown drain `serve` calls.
    /// Returns the count stopped. Serialized with `open` exactly like
    /// `stop_vps` — shutdown must not leave an in-flight open's child
    /// behind.
    pub async fn stop_all(&self) -> usize {
        let _open = self.open_lock.lock().await;
        let keys: Vec<(i64, u16)> = self.map.iter().map(|e| *e.key()).collect();
        let mut stopped = 0;
        for (id, port) in keys {
            if self.stop_locked(id, port).await {
                stopped += 1;
            }
        }
        stopped
    }

    /// Snapshot of live forwards (registration order unspecified).
    /// Dead children are reported nowhere — `get`/`list` check liveness
    /// and `open` reaps them outright.
    pub async fn list(&self) -> Vec<ForwardInfo> {
        self.map
            .iter_mut()
            .filter_map(|mut e| {
                matches!(e.child.try_wait(), Ok(None)).then(|| ForwardInfo {
                    vps_id: e.key().0,
                    remote_port: e.key().1,
                    local_port: e.local_port,
                })
            })
            .collect()
    }
}

/// `ssh.forward{vps_id, remote_port, local_port?} → {local_port, url}` —
/// open a managed `127.0.0.1:L → 127.0.0.1:R` tunnel to a box. Requires
/// the box's `key_ref`: key material is materialized host-side at
/// `~/.remotease/keys/vps-<id>` via `sys.keyfile.write` (0600, managed
/// dir — the same path the profile writer uses) and only the *path*
/// reaches the spawned `ssh` argv.
pub struct SshForwardCapability {
    forwards: Arc<ForwardManager>,
}

impl SshForwardCapability {
    pub fn new(forwards: Arc<ForwardManager>) -> Self {
        Self { forwards }
    }
}

fn vps_id(input: &Value) -> Result<i64, CapabilityError> {
    let id = input["vps_id"]
        .as_i64()
        .ok_or_else(|| invalid("vps_id must be an integer"))?;
    if id <= 0 {
        return Err(invalid("vps_id must be positive"));
    }
    Ok(id)
}

fn port(input: &Value, key: &str, required: bool) -> Result<Option<u16>, CapabilityError> {
    match input.get(key) {
        None | Some(Value::Null) if !required => Ok(None),
        None | Some(Value::Null) => Err(invalid(format!("{key} is required"))),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| invalid(format!("{key} must be an integer")))?;
            let port = u16::try_from(n)
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| invalid(format!("{key} must be in 1..=65535")))?;
            Ok(Some(port))
        }
    }
}

/// `ssh` parses its own argv, so a `user`/`host` value is not safe merely
/// by being a discrete argument — one beginning with `-` is consumed as
/// another option (`-oProxyCommand=…` runs a command). `host` arrives
/// canonicalized from `IpAddr`; `ssh_user` is operator text and gets a
/// strict charset check before it ever reaches argv.
fn check_ssh_user(user: &str) -> Result<(), CapabilityError> {
    let ok = !user.is_empty()
        && user.len() <= 64
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && user
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    if ok {
        Ok(())
    } else {
        Err(invalid(
            "ssh_user contains characters unsafe for a remote command",
        ))
    }
}

#[async_trait]
impl Capability for SshForwardCapability {
    fn name(&self) -> &'static str {
        "ssh.forward"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "remote_port": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 65535,
                        "description": "Port on the box the tunnel reaches (its own 127.0.0.1)"
                    },
                    "local_port": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 65535,
                        "description": "Optional loopback port; an ephemeral one is allocated when absent"
                    }
                },
                "required": ["vps_id", "remote_port"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "local_port": { "type": "integer" },
                    "url": { "type": "string" }
                },
                "required": ["local_port", "url"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        // A loopback tunnel is not destructive and returns instantly —
        // no job gating. Documented here because it differs from the
        // job-scoped provider lifecycle caps: the forward mutates nothing
        // remote and spends nothing; it only adds a local listener.
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = vps_id(&input)?;
        let remote_port = port(&input, "remote_port", true)?.expect("required");
        let local_port = port(&input, "local_port", false)?.unwrap_or(0);

        let vps = ctx.inventory.get_vps(vps_id).await.map_err(|e| match e {
            InventoryError::NotFound(_) => CapabilityError::NotFound(format!("vps {vps_id}")),
            other => internal(other.to_string()),
        })?;
        let key_ref = vps.key_ref.clone().ok_or_else(|| {
            invalid("box has no key credential — provision or import an ssh key first")
        })?;
        check_ssh_user(&vps.ssh_user)?;

        // The spawned `ssh` enforces the same pin `ssh.exec` does — a
        // managed known_hosts file built from inventory, never TOFU.
        // Rows predating host-key capture get theirs verified and
        // backfilled by one real connection (the pin check runs on it).
        let vps = if vps.host_key.is_none() {
            SshPool::new(Arc::clone(&ctx.secrets), ctx.inventory.clone())
                .verify_probe(vps_id)
                .await
                .map_err(|e| {
                    CapabilityError::Internal(format!("host key not pinned and probe failed: {e}"))
                })?;
            ctx.inventory.get_vps(vps_id).await.map_err(|e| match e {
                InventoryError::NotFound(_) => CapabilityError::NotFound(format!("vps {vps_id}")),
                other => internal(other.to_string()),
            })?
        } else {
            vps
        };
        let host_key = vps
            .host_key
            .clone()
            .ok_or_else(|| invalid("box has no pinned host key — run ssh.probe first"))?;

        // Materialize the key through the registry so the `ssh_key:*`-only
        // gate and 0600 managed-dir write stay in `sys.keyfile.write` —
        // this call reuses that capability verbatim rather than carrying
        // a second materialization path.
        let written = ctx
            .registry
            .invoke_nested(
                ctx,
                "sys.keyfile.write",
                json!({ "secret_ref": key_ref.0, "name": format!("vps-{vps_id}") }),
            )
            .await?;
        let keyfile = PathBuf::from(
            written["path"]
                .as_str()
                .ok_or_else(|| internal("sys.keyfile.write reply missing path"))?,
        );

        // The managed known_hosts line: `host algo base64`, bracketed
        // `[host]:port` for non-default ports (OpenSSH's own format).
        let authority = if vps.ssh_port == 22 {
            vps.ip.to_string()
        } else {
            format!("[{}]:{}", vps.ip, vps.ssh_port)
        };
        let kh_line = format!("{authority} {host_key}\n");
        let written = ctx
            .registry
            .invoke_nested(
                ctx,
                "sys.managed_file.write",
                json!({
                    "path": format!("keys/vps-{vps_id}.known_hosts"),
                    "content_b64": base64::engine::general_purpose::STANDARD.encode(kh_line),
                    "mode": "0600",
                }),
            )
            .await?;
        let known_hosts = PathBuf::from(
            written["path"]
                .as_str()
                .ok_or_else(|| internal("sys.managed_file.write reply missing path"))?,
        );

        let spec = ForwardSpec {
            vps_id,
            keyfile,
            user: vps.ssh_user.clone(),
            host: vps.ip.to_string(),
            known_hosts,
            port: vps.ssh_port,
            local_port,
            remote_port,
        };
        let local_port = self.forwards.open(&spec).await?;
        Ok(json!({
            "local_port": local_port,
            "url": format!("http://127.0.0.1:{local_port}"),
        }))
    }
}

/// `ssh.forward_status{vps_id?, remote_port?}` — a pure read of
/// [`ForwardManager`] state. With `remote_port` it answers
/// `{forward: {local_port, url}|null}` for that tunnel; without it,
/// `{forwards: [...]}` lists every live forward (optionally filtered to
/// one box). This is the lookup path `ssh.forward` cannot be: that cap
/// rewrites the managed keyfile and spawns a tunnel when none exists, so
/// a status caller (e.g. `dev.status`) asking "is there a forward?" must
/// use this instead. No inventory read either — forwards are
/// process-local state, and an unknown box simply has none.
pub struct SshForwardStatusCapability {
    forwards: Arc<ForwardManager>,
}

impl SshForwardStatusCapability {
    pub fn new(forwards: Arc<ForwardManager>) -> Self {
        Self { forwards }
    }
}

#[async_trait]
impl Capability for SshForwardStatusCapability {
    fn name(&self) -> &'static str {
        "ssh.forward_status"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": {
                        "type": "integer",
                        "description": "Filter to one box; required when remote_port is given"
                    },
                    "remote_port": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 65535,
                        "description": "Box-side port the tunnel reaches; absent lists live forwards"
                    }
                },
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "forward": {
                        "type": ["object", "null"],
                        "description": "{local_port, url} while a tunnel is live, else null (remote_port given)"
                    },
                    "forwards": {
                        "type": "array",
                        "description": "Live forwards, vps_id-filtered (remote_port absent)"
                    }
                }
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        // A pure read — no spawn, no keyfile write, no remote mutation.
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        match port(&input, "remote_port", false)? {
            Some(remote_port) => {
                let vps_id = vps_id(&input)?;
                let forward = self.forwards.get(vps_id, remote_port).await.map(|f| {
                    json!({
                        "local_port": f.local_port,
                        "url": format!("http://127.0.0.1:{}", f.local_port),
                    })
                });
                Ok(json!({ "forward": forward }))
            }
            None => {
                let vps_id = match input.get("vps_id") {
                    None | Some(Value::Null) => None,
                    _ => Some(vps_id(&input)?),
                };
                let forwards: Vec<Value> = self
                    .forwards
                    .list()
                    .await
                    .into_iter()
                    .filter(|f| vps_id.is_none_or(|id| f.vps_id == id))
                    .map(|f| {
                        json!({
                            "vps_id": f.vps_id,
                            "remote_port": f.remote_port,
                            "local_port": f.local_port,
                            "url": format!("http://127.0.0.1:{}", f.local_port),
                        })
                    })
                    .collect();
                Ok(json!({ "forwards": forwards }))
            }
        }
    }
}

/// `ssh.forward_stop{vps_id, remote_port?} → {stopped}` — kill managed
/// forwards for a box: one port, or all of them when `remote_port` is
/// absent. Stopping is idempotent (`stopped: 0` is a clean answer, not an
/// error) and needs no inventory row — forwards are process-local state.
pub struct SshForwardStopCapability {
    forwards: Arc<ForwardManager>,
}

impl SshForwardStopCapability {
    pub fn new(forwards: Arc<ForwardManager>) -> Self {
        Self { forwards }
    }
}

#[async_trait]
impl Capability for SshForwardStopCapability {
    fn name(&self) -> &'static str {
        "ssh.forward_stop"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "remote_port": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 65535,
                        "description": "Stop only this box-side port; absent stops every forward for the box"
                    }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "stopped": { "type": "integer" } },
                "required": ["stopped"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        // Closing a tunnel mutates no remote state — not destructive.
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = vps_id(&input)?;
        let remote_port = port(&input, "remote_port", false)?;
        let stopped = match remote_port {
            Some(p) => usize::from(self.forwards.stop(vps_id, p).await),
            None => self.forwards.stop_vps(vps_id).await,
        };
        Ok(json!({ "stopped": stopped }))
    }
}

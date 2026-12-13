//! Agent shell: spawn the user's own agentic CLI under a PTY with a
//! generated platform context doc and an MCP client config fragment.
//!
//! [`ShellManager::open`] writes `{data_dir}/context.md` (inventory
//! names/statuses, installed apps, recent jobs — refs only, never secret
//! material: this crate does not even depend on `remotease-secrets`) and a
//! `{data_dir}/remotease.mcp.json` client fragment, then spawns the CLI
//! under `portable-pty` with `cwd` set and `REMOTEASE_MCP_CONFIG` pointing
//! at the fragment. The web surface bridges xterm.js ↔ pty over
//! `/ws/shells/{id}`.
//!
//! Missing CLIs fail closed with [`ShellError::CliNotInstalled`] carrying an
//! install hint — M1 never auto-installs a CLI.
//!
//! [`ShellManager::open_remote`] is the same shell on a managed box: it
//! registry-invokes `ssh.probe`/`sys.keyfile.write`/`ssh.known_hosts`/
//! `ssh.exec` (in that order — probe→keyfile→pin→bootstrap), mints the
//! session-scoped MCP token, then spawns `ssh -tt -R
//! 127.0.0.1:<fwd>:127.0.0.1:<api>` under the same `PtySession` the local
//! path uses. The token is revoked when the shell closes or is reaped.

pub mod chat;
mod context;
mod operator;
mod pty;
mod remote;
pub mod sandbox;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_mcp::McpHttpTransport;
use remotease_registry::{Actor, CapabilityError, Registry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

pub use operator::OperatorInfo;
pub use pty::{PtyEvent, PtySession};

/// Agentic CLIs the shell can spawn. Serialized lowercase for the
/// `POST /api/shells` request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliKind {
    Claude,
    Devin,
    Aider,
    Codex,
    Gemini,
    /// Plain system shell — `sh` on unix, `pwsh`/`cmd` on Windows —
    /// always expected to exist; also the test target.
    Sh,
}

impl CliKind {
    /// Inverse of the lowercase wire name (`claude`, `sh`, …).
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "claude" => CliKind::Claude,
            "devin" => CliKind::Devin,
            "aider" => CliKind::Aider,
            "codex" => CliKind::Codex,
            "gemini" => CliKind::Gemini,
            "sh" => CliKind::Sh,
            _ => return None,
        })
    }

    /// The kind's canonical name — also the remote command's binary
    /// name in `open_remote`.
    pub(crate) fn binary(self) -> &'static str {
        match self {
            CliKind::Claude => "claude",
            CliKind::Devin => "devin",
            CliKind::Aider => "aider",
            CliKind::Codex => "codex",
            CliKind::Gemini => "gemini",
            CliKind::Sh => "sh",
        }
    }

    /// Binary names probed on the search path, in order. Windows has no
    /// `sh`, so the plain-shell kind falls back to `pwsh`, then `cmd`
    /// (always present).
    fn binaries(self) -> &'static [&'static str] {
        match self {
            CliKind::Claude => &["claude"],
            CliKind::Devin => &["devin"],
            CliKind::Aider => &["aider"],
            CliKind::Codex => &["codex"],
            CliKind::Gemini => &["gemini"],
            #[cfg(unix)]
            CliKind::Sh => &["sh"],
            #[cfg(not(unix))]
            CliKind::Sh => &["pwsh", "cmd"],
        }
    }

    /// Recovery hint surfaced to the user when the binary is absent.
    fn install_hint(self) -> &'static str {
        match self {
            CliKind::Claude => "install Claude Code: npm i -g @anthropic-ai/claude-code",
            CliKind::Devin => "install the Devin CLI for your account: https://docs.devin.ai",
            CliKind::Aider => "install aider: pip install aider-chat",
            CliKind::Codex => "install the Codex CLI: npm i -g @openai/codex",
            CliKind::Gemini => "install the Gemini CLI: npm i -g @google/gemini-cli",
            #[cfg(unix)]
            CliKind::Sh => "a POSIX `sh` is required on the host",
            #[cfg(not(unix))]
            CliKind::Sh => "pwsh or cmd is required on the host",
        }
    }

    /// Command-line args that attach this CLI to the platform's MCP
    /// server (`mcp_config` is the `{data_dir}/remotease.mcp.json`
    /// fragment written on each `open`). CLIs without a documented MCP
    /// flag get none — `REMOTEASE_MCP_CONFIG`/`REMOTEASE_CONTEXT` are
    /// still exported for them to use if they support it.
    pub(crate) fn spawn_args(self, mcp_config: &Path) -> Vec<String> {
        let path = mcp_config.to_string_lossy().into_owned();
        match self {
            CliKind::Claude => vec!["--mcp-config".to_string(), path],
            // Codex and Gemini keep MCP config in user-level files
            // (`codex mcp add` / `gemini mcp add`) — neither has a
            // documented config-file flag to pass here.
            // Aider has no MCP client at all, and exits on unknown flags.
            CliKind::Aider | CliKind::Devin | CliKind::Codex | CliKind::Gemini | CliKind::Sh => {
                Vec::new()
            }
        }
    }
}

/// Operator workspaces are throwaway (a brief + a few config files);
/// best-effort delete the ones older than a day each time one is created.
async fn prune_operator_workspaces(root: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(root).await else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    while let Ok(Some(entry)) = entries.next_entry().await {
        let old = entry
            .metadata()
            .await
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff);
        if old {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

/// `<data_dir>/runtime/node/bin` + `<data_dir>/runtime/cli/bin` on unix,
/// the prefix roots on Windows — the `cli.bootstrap` install layout. The
/// layout is owned by `remotease-platform-caps::cli_bootstrap` — keep in
/// sync.
fn managed_bin_dirs(data_dir: &Path) -> [PathBuf; 2] {
    let runtime = data_dir.join("runtime");
    #[cfg(unix)]
    {
        [runtime.join("node/bin"), runtime.join("cli/bin")]
    }
    #[cfg(not(unix))]
    {
        [runtime.join("node"), runtime.join("cli")]
    }
}

/// Effective search PATH for spawned agent CLIs: the managed prelude
/// first, then `base` (the manager's search-path override or the process
/// `PATH`). A `cli.bootstrap` install wins by order; the user's PATH is
/// prepended-to, never replaced.
pub fn cli_search_path(data_dir: &Path, base: Option<OsString>) -> OsString {
    let mut dirs: Vec<PathBuf> = managed_bin_dirs(data_dir).into();
    if let Some(base) = base {
        dirs.extend(std::env::split_paths(&base));
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

/// Opaque id of an open shell session (a ULID).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ShellId(pub String);

#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    /// The requested CLI's binary was not found on the search path. The
    /// hint is surfaced in the UI; M1 performs no auto-install.
    #[error("cli not installed: {name} — {install_hint}")]
    CliNotInstalled { name: String, install_hint: String },
    #[error("shell not found: {0}")]
    NotFound(String),
    /// `open_remote` was called on a manager with no `McpHttpTransport` —
    /// the server wires one shared with `/mcp/{token}` at startup.
    #[error("remote shells unavailable: no MCP transport configured")]
    RemoteNotConfigured,
    /// The box did not answer `ssh.probe`, or the bootstrap `ssh.exec`
    /// could not write `~/.remotease/` on it.
    #[error("vps {vps_id} unreachable: {message}")]
    VpsUnreachable { vps_id: i64, message: String },
    /// Input rejected before any spawn or capability call (unsafe
    /// `ssh_user`/`cwd`, or a credential the remote path cannot use).
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// A registry invoke failed — carries the capability's own error
    /// (not-found, permission, internal) up to the API error envelope.
    #[error("capability error: {0}")]
    Capability(#[from] CapabilityError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("inventory error: {0}")]
    Inventory(#[from] remotease_inventory::InventoryError),
    #[error("jobs error: {0}")]
    Jobs(#[from] remotease_jobs::JobError),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("pty error: {0}")]
    Pty(String),
}

impl ShellError {
    /// Stable code for the API error envelope.
    pub fn code(&self) -> &'static str {
        match self {
            ShellError::CliNotInstalled { .. } => "cli_not_installed",
            ShellError::NotFound(_) => "not_found",
            ShellError::RemoteNotConfigured => "remote_not_configured",
            ShellError::VpsUnreachable { .. } => "vps_unreachable",
            ShellError::InvalidInput(_) => "invalid_input",
            ShellError::Capability(e) => e.code(),
            _ => "internal",
        }
    }
}

/// Owns every live shell. Cheap to clone — clones share the session table.
pub struct ShellManager {
    registry: Registry,
    inventory: Inventory,
    jobs: Jobs,
    /// `{data_dir}/context.md` and `{data_dir}/remotease.mcp.json` are
    /// (re)written under here on every `open`.
    data_dir: PathBuf,
    /// PATH-style search list for CLI binaries; `None` = process `PATH`.
    /// Overridable so tests can guarantee a binary is absent.
    search_path: Option<OsString>,
    /// The `McpHttpTransport` the web surface serves `/mcp/{token}` on,
    /// plus the loopback API port the `-R` forward reaches back to.
    /// `None` disables `open_remote`.
    remote: Option<RemoteShells>,
    /// The `remotease` executable that runs `sandbox-exec`. When set and
    /// the kernel supports Landlock, operator shells are filesystem-
    /// sandboxed (see [`sandbox`]). `None` = never sandbox (tests whose
    /// binary is not `remotease`).
    sandbox_launcher: Option<PathBuf>,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    seq: Arc<AtomicU64>,
}

/// How long a spawned remote `ssh` must survive before `open_remote`
/// trusts it. `PtySession::spawn` returns once the child forks, but the
/// failure `ExitOnForwardFailure` exists for — a lost box-side `-R`
/// bind — kills ssh asynchronously *after* spawn returns, so without
/// this wait the port retry could never fire: the session would
/// register, die, and revoke instead of retrying on a fresh draw. A
/// child that outlives the window is a live shell; one that exits
/// inside it counts as a failed spawn attempt.
const EARLY_EXIT_WINDOW: Duration = Duration::from_secs(2);

/// What a remote shell needs beyond the local path: the shared token
/// registry (mint on open, revoke on close/reap) and the API bind the
/// box's `-R` forward targets — IP included so an IPv6-loopback serve
/// emits an `[::1]` target, not a dead `127.0.0.1` one.
#[derive(Clone)]
struct RemoteShells {
    transport: McpHttpTransport,
    api_bind: std::net::SocketAddr,
}

/// What `/api/shells` and `remotease shell list` show per session.
pub struct ShellInfo {
    /// The session id `/ws/shells/{id}` and `DELETE /api/shells/{id}` use.
    pub id: String,
    /// The CLI the pty spawned (`claude`, `sh`, …).
    pub cli: String,
    /// The managed box's id when this is a remote shell — absent local.
    pub vps_id: Option<i64>,
    /// `true` once the child exited (the row lingers until reaped).
    pub exited: bool,
    /// Directory the shell was started in (local path, or a path on the
    /// box). Absent for operator shells (an ephemeral workspace) and for
    /// a remote shell started in the SSH user's home.
    pub cwd: Option<String>,
    /// Started as a Remotease operator.
    pub operator: bool,
    /// Open order (ascending) — "most recent" is the highest.
    pub seq: u64,
    /// The `shell_history` row this session belongs to.
    pub history_id: Option<i64>,
}

/// Optional knobs for the `*_opts` open methods.
#[derive(Debug, Clone, Default)]
pub struct OpenOpts {
    /// Reopen this `shell_history` row (touch it) instead of recording
    /// a new one. An unknown id falls back to recording a new row.
    pub history_id: Option<i64>,
    /// Name for a new history row; defaults to `<cli> · <dir>`.
    pub name: Option<String>,
    /// [`open_remote_opts`](ShellManager::open_remote_opts) only: the OS
    /// user to run as. `None` means the box's orchestration identity
    /// (`vps.ssh_user`) — byte-for-byte today's behavior. Resolves to a
    /// direct login when that user has its own key credential in
    /// `vps_user_credentials`, otherwise the remote command runs via
    /// `sudo -u <os_user>` through the orchestration identity.
    pub os_user: Option<String>,
}

/// How a requested `os_user` resolves for [`ShellManager::open_remote_opts`].
struct ShellIdentity {
    /// The user the `ssh` client actually logs in as.
    login_user: String,
    /// Opaque ref to the SSH private key `sys.keyfile.write` materializes.
    key_ref: String,
    /// `Some(user)` when `login_user` is the orchestration identity but
    /// the agent CLI itself must run as a different user via sudo.
    sudo_target: Option<String>,
}

/// [`ShellManager::open_with`]'s parameters — bundled past clippy's
/// too-many-arguments so adding another knob (as `OpenOpts` already did)
/// doesn't mean yet another positional parameter.
#[derive(Default)]
struct OpenWith {
    args_override: Option<Vec<String>>,
    extra_env: Vec<(String, String)>,
    /// A pre-minted (shell id, MCP token, transport): the session takes
    /// that id and revokes the token when it closes or exits.
    scoped: Option<(String, String, McpHttpTransport)>,
    /// Run the CLI inside the filesystem sandbox via this launcher.
    sandbox: Option<(PathBuf, sandbox::Policy)>,
    opts: OpenOpts,
    operator: bool,
}

/// A registered session: the pty plus, for remote shells, the
/// session-scoped MCP token to revoke when the session leaves the table
/// (`close` or the reaper — either path must reach `revoke`). `cli` and
/// `vps_id` are list-only metadata — they exist so `shell list` can say
/// what each row is without re-deriving it from the spawn path.
struct SessionEntry {
    pty: Arc<PtySession>,
    mcp_token: Option<String>,
    transport: Option<McpHttpTransport>,
    cli: &'static str,
    vps_id: Option<i64>,
    cwd: Option<String>,
    operator: bool,
    seq: u64,
    history_id: Option<i64>,
}

impl SessionEntry {
    /// Revoke the minted token if this entry carried one. Idempotent in
    /// `McpTokens::revoke` — safe on the reaper path that also raced a
    /// `close`.
    fn revoke_token(&self) {
        if let (Some(token), Some(transport)) = (&self.mcp_token, &self.transport) {
            transport.revoke(token);
        }
    }
}

impl Clone for ShellManager {
    fn clone(&self) -> Self {
        Self {
            registry: self.registry.clone(),
            inventory: self.inventory.clone(),
            jobs: self.jobs.clone(),
            data_dir: self.data_dir.clone(),
            search_path: self.search_path.clone(),
            remote: self.remote.clone(),
            sandbox_launcher: self.sandbox_launcher.clone(),
            sessions: Arc::clone(&self.sessions),
            seq: Arc::clone(&self.seq),
        }
    }
}

impl ShellManager {
    pub fn new(registry: Registry, inventory: Inventory, jobs: Jobs, data_dir: PathBuf) -> Self {
        Self {
            registry,
            inventory,
            jobs,
            data_dir,
            search_path: None,
            remote: None,
            sandbox_launcher: None,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            seq: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Sandbox operator shells with `launcher` (`remotease sandbox-exec`).
    pub fn with_agent_sandbox(mut self, launcher: PathBuf) -> Self {
        self.sandbox_launcher = Some(launcher);
        self
    }

    /// Replace the CLI search path (a PATH-style, platform-separated list).
    /// Tests use an empty directory to force `CliNotInstalled`.
    pub fn with_cli_search_path(mut self, search_path: OsString) -> Self {
        self.search_path = Some(search_path);
        self
    }

    /// Enable [`Self::open_remote`]: `transport` is the same
    /// `McpHttpTransport` handle the web surface serves `POST /mcp/{token}`
    /// on — tokens minted here resolve there immediately — and
    /// `api_bind` is the loopback address the remote `-R` forward reaches
    /// back to (the spec's target family must match the listener's).
    pub fn with_mcp_transport(
        mut self,
        transport: McpHttpTransport,
        api_bind: std::net::SocketAddr,
    ) -> Self {
        self.remote = Some(RemoteShells {
            transport,
            api_bind,
        });
        self
    }

    /// Bootstrap the context doc + MCP fragment, then spawn `cli` under a
    /// PTY rooted at `cwd`.
    pub async fn open(&self, cli: CliKind, cwd: &Path) -> Result<ShellId, ShellError> {
        self.open_opts(cli, cwd, OpenOpts::default()).await
    }

    /// [`open`](Self::open) with history options (reopen / name).
    pub async fn open_opts(
        &self,
        cli: CliKind,
        cwd: &Path,
        opts: OpenOpts,
    ) -> Result<ShellId, ShellError> {
        self.open_with(
            cli,
            cwd,
            OpenWith {
                opts,
                ..Default::default()
            },
        )
        .await
    }

    /// Open `cli` as a Remotease **operator**: an isolated per-session
    /// workspace holding a generated brief (rules + capability catalog +
    /// platform context) and the MCP wiring each CLI supports; the CLI
    /// is spawned there. Returns what the launch achieved so the UI can
    /// say whether the CLI is locked to Remotease tools. Local only.
    pub async fn open_operator(&self, cli: CliKind) -> Result<(ShellId, OperatorInfo), ShellError> {
        self.open_operator_opts(cli, OpenOpts::default()).await
    }

    /// [`open_operator`](Self::open_operator) with history options.
    pub async fn open_operator_opts(
        &self,
        cli: CliKind,
        opts: OpenOpts,
    ) -> Result<(ShellId, OperatorInfo), ShellError> {
        if cli == CliKind::Sh {
            return Err(ShellError::InvalidInput(
                "operator mode needs an agent CLI, not a plain shell".to_string(),
            ));
        }
        let context_doc = context::render(&self.registry, &self.inventory, &self.jobs).await?;
        let mcp_config = context::write_mcp_config(&self.data_dir).await?;
        let mcp_json = tokio::fs::read_to_string(&mcp_config).await?;
        let catalog = self.registry.list(&Actor::Agent("operator".to_string()));
        let brief = operator::render_brief(&catalog, &context_doc);

        let root = self.data_dir.join("operator");
        prune_operator_workspaces(&root).await;
        let workspace = root.join(ulid::Ulid::new().to_string());
        tokio::fs::create_dir_all(&workspace).await?;

        // Agent-scoped access: when serve's MCP transport is attached, this
        // shell gets its own token for /mcp/{token}, revoked when the shell
        // ends. The CLI then never runs the stdio bridge, which would carry
        // the operator's session token. Aider has no MCP client, so it gets none.
        let shell_id = ulid::Ulid::new().to_string();
        let scoped = match &self.remote {
            Some(r) if cli != CliKind::Aider => {
                let token = r.transport.mint(&shell_id);
                let url = format!("http://{}/mcp/{token}", r.api_bind);
                Some((token, url, r.transport.clone()))
            }
            _ => None,
        };
        let revoke = |scoped: &Option<(String, String, McpHttpTransport)>| {
            if let Some((token, _, transport)) = scoped {
                transport.revoke(token);
            }
        };

        let result = async {
            let plan = operator::plan(
                cli,
                &brief,
                &mcp_config,
                &mcp_json,
                &workspace.join("remotease-brief.md"),
                scoped.as_ref().map(|(_, url, _)| url.as_str()),
            )
            .ok_or_else(|| ShellError::InvalidInput("not an agent CLI".to_string()))?;
            for (rel, contents) in &plan.files {
                let path = workspace.join(rel);
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::write(&path, contents).await?;
            }
            let session = scoped
                .as_ref()
                .map(|(token, _, transport)| (shell_id.clone(), token.clone(), transport.clone()));
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let sandbox = match (&self.sandbox_launcher, home) {
                (Some(exe), Some(home)) if sandbox::supported() => Some((
                    exe.clone(),
                    sandbox::Policy::for_agent(
                        &home,
                        &self.data_dir,
                        &workspace,
                        &self.data_dir.join("runtime"),
                    ),
                )),
                _ => None,
            };
            let mut info = plan.info;
            info.sandboxed = sandbox.is_some();
            let id = self
                .open_with(
                    cli,
                    &workspace,
                    OpenWith {
                        args_override: Some(plan.args),
                        extra_env: plan.env,
                        scoped: session,
                        sandbox,
                        opts,
                        operator: true,
                    },
                )
                .await?;
            Ok::<_, ShellError>((id, info))
        }
        .await;
        if result.is_err() {
            revoke(&scoped);
        }
        result
    }

    async fn open_with(
        &self,
        cli: CliKind,
        cwd: &Path,
        params: OpenWith,
    ) -> Result<ShellId, ShellError> {
        let OpenWith {
            args_override,
            extra_env,
            scoped,
            sandbox,
            opts,
            operator,
        } = params;
        // PATH scanning and PTY spawn are blocking syscalls — keep them
        // off the runtime threads.
        let search_path = self.search_path.clone();
        let data_dir = self.data_dir.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            // Managed runtime bins (from `cli.bootstrap`) precede the
            // search path — both for resolution here and the child env.
            let effective =
                cli_search_path(&data_dir, search_path.or_else(|| std::env::var_os("PATH")));
            resolve_program(Some(&effective), cli.binaries()).map(|p| (p, effective))
        })
        .await
        .map_err(|e| ShellError::Pty(format!("cli resolve task: {e}")))?
        .ok_or_else(|| ShellError::CliNotInstalled {
            name: cli.binary().to_string(),
            install_hint: cli.install_hint().to_string(),
        })?;
        let (program, effective_path) = resolved;

        context::write_context(&self.registry, &self.inventory, &self.jobs, &self.data_dir).await?;
        let mcp_config = context::write_mcp_config(&self.data_dir).await?;
        let context_path = self.data_dir.join(context::CONTEXT_FILE_NAME);

        let mut env = vec![
            (
                "PATH".to_string(),
                effective_path.to_string_lossy().into_owned(),
            ),
            (
                "REMOTEASE_MCP_CONFIG".to_string(),
                mcp_config.to_string_lossy().into_owned(),
            ),
            (
                "REMOTEASE_CONTEXT".to_string(),
                context_path.to_string_lossy().into_owned(),
            ),
        ];
        env.extend(extra_env);
        let mut args = args_override.unwrap_or_else(|| cli.spawn_args(&mcp_config));
        let mut program = program;
        if let Some((launcher, policy)) = sandbox {
            // `remotease sandbox-exec --ro … --rw … -- CLI ARGS…`: the
            // launcher locks itself down, then execs the CLI.
            let mut wrapped = vec!["sandbox-exec".to_string()];
            wrapped.extend(policy.to_args());
            wrapped.push("--".into());
            wrapped.push(program.to_string_lossy().into_owned());
            wrapped.append(&mut args);
            args = wrapped;
            program = launcher;
        }
        let cwd = cwd.to_path_buf();
        let cwd_text = (!operator).then(|| cwd_for_display(&cwd));
        let session =
            tokio::task::spawn_blocking(move || PtySession::spawn(&program, &args, &cwd, &env))
                .await
                .map_err(|e| ShellError::Pty(format!("pty spawn task: {e}")))??;
        let session = Arc::new(session);
        let (id, mcp_token, transport) = match scoped {
            Some((id, token, transport)) => (ShellId(id), Some(token), Some(transport)),
            None => (ShellId(ulid::Ulid::new().to_string()), None, None),
        };
        let history_id = self
            .record_history(&opts, cli, cwd_text.as_deref(), None, operator)
            .await;
        self.sessions
            .lock()
            .expect("sessions lock poisoned")
            .insert(
                id.0.clone(),
                SessionEntry {
                    pty: Arc::clone(&session),
                    mcp_token,
                    transport,
                    cli: cli.binary(),
                    vps_id: None,
                    cwd: cwd_text,
                    operator,
                    seq: self.seq.fetch_add(1, Ordering::Relaxed),
                    history_id,
                },
            );
        self.install_reaper(id.0.clone(), &session, history_id);
        Ok(id)
    }

    /// Open an agent shell whose process runs on managed box `vps_id`.
    ///
    /// The transport is a spawned `ssh -tt` under `portable-pty` — the
    /// local pty IS the interactive channel, so the WS bridge and the
    /// reaper work exactly as for a local shell. Before spawning, the
    /// box is probed and pinned (`ssh.probe`), the managed keyfile and
    /// `known_hosts` are materialized (`sys.keyfile.write`,
    /// `ssh.known_hosts`), and the shell's own `~/.remotease/mcp-<id>.json` +
    /// `context-<id>.md` are written on the box (`ssh.exec`). The remote
    /// command the sshd runs is `cd <cwd> && env
    /// REMOTEASE_MCP_CONFIG=… <cli> <mcp-args>`; `cwd` defaults to the SSH
    /// user's home.
    ///
    /// The only credential that reaches the box is the session-scoped
    /// MCP token inside `mcp-<id>.json`, usable only through the `-R`
    /// loopback forward to this platform's API — never an SSH key, never
    /// the bearer.
    pub async fn open_remote(
        &self,
        actor: Actor,
        vps_id: i64,
        cli: CliKind,
        cwd: Option<&str>,
    ) -> Result<ShellId, ShellError> {
        self.open_remote_opts(actor, vps_id, cli, cwd, OpenOpts::default())
            .await
    }

    /// Resolve `os_user` on `vps` to a [`ShellIdentity`]: direct login
    /// when it is the box's own `ssh_user` or has its own
    /// `vps_user_credentials` row with a key ref (remote shells need key
    /// auth — a password-only per-user credential still falls back to
    /// sudo), otherwise a `sudo -u` fallback via the orchestration
    /// identity.
    async fn resolve_shell_identity(
        &self,
        actor: &Actor,
        vps: &remotease_inventory::Vps,
        os_user: Option<&str>,
    ) -> Result<ShellIdentity, ShellError> {
        let vps_id = vps.id;
        let vps_key_ref = || -> Result<String, ShellError> {
            vps.key_ref.clone().map(|r| r.to_string()).ok_or_else(|| {
                ShellError::InvalidInput(format!(
                    "vps {vps_id} has no ssh_key ref — remote shells need key auth"
                ))
            })
        };
        let target = match os_user {
            None => {
                return Ok(ShellIdentity {
                    login_user: vps.ssh_user.clone(),
                    key_ref: vps_key_ref()?,
                    sudo_target: None,
                });
            }
            Some(u) if u == vps.ssh_user => {
                return Ok(ShellIdentity {
                    login_user: vps.ssh_user.clone(),
                    key_ref: vps_key_ref()?,
                    sudo_target: None,
                });
            }
            Some(u) => u,
        };
        remote::check_ssh_user(target)?;
        let listed = self
            .registry
            .invoke(
                actor.clone(),
                "inventory.vps_user_credentials.list",
                json!({ "vps_id": vps_id }),
            )
            .await
            .map_err(ShellError::Capability)?;
        let own_key = listed["credentials"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["os_user"].as_str() == Some(target))
            .and_then(|c| c["key_ref"].as_str())
            .map(str::to_string);
        match own_key {
            Some(key_ref) => Ok(ShellIdentity {
                login_user: target.to_string(),
                key_ref,
                sudo_target: None,
            }),
            None => Ok(ShellIdentity {
                login_user: vps.ssh_user.clone(),
                key_ref: vps_key_ref()?,
                sudo_target: Some(target.to_string()),
            }),
        }
    }

    /// [`open_remote`](Self::open_remote) with history options.
    pub async fn open_remote_opts(
        &self,
        actor: Actor,
        vps_id: i64,
        cli: CliKind,
        cwd: Option<&str>,
        opts: OpenOpts,
    ) -> Result<ShellId, ShellError> {
        let remote = self.remote.clone().ok_or(ShellError::RemoteNotConfigured)?;

        // The remote shell's only host requirement is a local `ssh`
        // client — the box needs nothing preinstalled beyond sshd and a
        // POSIX shell (the bootstrap is plain `mkdir`/`base64`).
        let search_path = self.search_path.clone();
        let ssh =
            tokio::task::spawn_blocking(move || resolve_program(search_path.as_deref(), &["ssh"]))
                .await
                .map_err(|e| ShellError::Pty(format!("ssh resolve task: {e}")))?
                .ok_or_else(|| ShellError::CliNotInstalled {
                    name: "ssh".to_string(),
                    install_hint: "install an OpenSSH client".to_string(),
                })?;

        let vps = self.inventory.get_vps(vps_id).await.map_err(|e| match e {
            remotease_inventory::InventoryError::NotFound(_) => {
                ShellError::NotFound(format!("vps {vps_id}"))
            }
            other => ShellError::Inventory(other),
        })?;
        // BatchMode=yes makes a password prompt unanswerable — a remote
        // shell requires a managed keyfile, resolved per the chosen
        // os_user: direct login with that user's own key when
        // configured, otherwise the orchestration identity with the
        // agent CLI itself run via sudo -u <os_user>.
        let identity = self
            .resolve_shell_identity(&actor, &vps, opts.os_user.as_deref())
            .await?;
        remote::check_ssh_user(&identity.login_user)?;
        let key_ref = identity.key_ref.clone();
        // Probe → pin. `ssh.probe` establishes the host-key pin on first
        // contact and hard-fails on a pin change; `reachable:false` is
        // the clean unreachable path.
        let probe = self
            .registry
            .invoke(actor.clone(), "ssh.probe", json!({ "vps_id": vps_id }))
            .await
            .map_err(ShellError::Capability)?;
        if probe.get("reachable").and_then(Value::as_bool) != Some(true) {
            return Err(ShellError::VpsUnreachable {
                vps_id,
                message: probe
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("ssh probe failed")
                    .to_string(),
            });
        }

        let keyfile = cap_path(
            &self
                .registry
                .invoke(
                    actor.clone(),
                    "sys.keyfile.write",
                    json!({ "secret_ref": key_ref, "name": format!("vps-{vps_id}") }),
                )
                .await
                .map_err(ShellError::Capability)?,
            "sys.keyfile.write",
        )?;
        let known_hosts = cap_path(
            &self
                .registry
                .invoke(
                    actor.clone(),
                    "ssh.known_hosts",
                    json!({ "vps_id": vps_id }),
                )
                .await
                .map_err(ShellError::Capability)?,
            "ssh.known_hosts",
        )?;

        // The context doc travels inside the bootstrap `ssh.exec` rather
        // than landing in `data_dir` — render it before minting so a
        // render failure leaks no token.
        let context_doc = context::render(&self.registry, &self.inventory, &self.jobs).await?;

        let id = ShellId(ulid::Ulid::new().to_string());
        let token = remote.transport.mint(&id.0);
        // Per-shell remote paths keep two shells on one SSH account from
        // overwriting each other's mcp-<id>.json/context-<id>.md.
        let remote_command =
            remote::remote_command(cwd, cli, &id.0, identity.sudo_target.as_deref())?;

        // Bound the forward-port pick: a fresh draw per attempt, one
        // retry. A failed first spawn re-bootstraps `mcp-<id>.json` so the box
        // always reads the port the retry binds. A failed `ssh.exec`
        // bootstrap fails the open outright — the probe just proved the
        // box, so a write failure is not a port conflict.
        let mut pty = None;
        let mut spawn_err = None;
        for _attempt in 0..2 {
            let fwd_port = remote::pick_forward_port();
            let mcp_config = remote::remote_mcp_config(fwd_port, &token);
            let mut bootstrap_input = json!({
                "vps_id": vps_id,
                "cmd": remote::bootstrap_command(&mcp_config, &context_doc, &id.0),
            });
            if let Some(target) = &identity.sudo_target {
                bootstrap_input["user"] = json!(target);
            }
            let bootstrap = self
                .registry
                .invoke(actor.clone(), "ssh.exec", bootstrap_input)
                .await
                .map_err(ShellError::Capability);
            let bootstrap = match bootstrap {
                Ok(out) => out,
                Err(e) => {
                    remote.transport.revoke(&token);
                    return Err(e);
                }
            };
            if bootstrap.get("exit_code").and_then(Value::as_i64) != Some(0) {
                remote.transport.revoke(&token);
                return Err(ShellError::VpsUnreachable {
                    vps_id,
                    message: format!(
                        "remote bootstrap failed (exit {}): {}",
                        bootstrap["exit_code"],
                        bootstrap
                            .get("stderr")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .trim()
                    ),
                });
            }

            let argv = remote::remote_ssh_argv(&remote::RemoteSshSpec {
                keyfile: keyfile.clone(),
                user: identity.login_user.clone(),
                host: vps.ip.to_string(),
                known_hosts: known_hosts.clone(),
                ssh_port: vps.ssh_port,
                fwd_port,
                api_bind: remote.api_bind,
                remote_command: remote_command.clone(),
            });
            let program = ssh.clone();
            let cwd_dir = self.data_dir.clone();
            let spawned = tokio::task::spawn_blocking(move || {
                PtySession::spawn(&program, &argv[1..], &cwd_dir, &[])
            })
            .await
            .map_err(|e| ShellError::Pty(format!("pty spawn task: {e}")))
            .and_then(|r| r);
            match spawned {
                Ok(s) => match early_exit(&s).await {
                    None => {
                        pty = Some(s);
                        break;
                    }
                    Some(tail) => {
                        // Spawned but dead inside the early-exit window
                        // — the async kill `ExitOnForwardFailure` deals
                        // on a lost box-side `-R` bind is the collision
                        // the retry exists for.
                        spawn_err = Some(ShellError::Pty(format!(
                            "remote ssh exited during connect{tail}"
                        )));
                    }
                },
                Err(e) => {
                    // The retry's fresh port draw is the recovery — keep
                    // the error so a doubly-failed spawn is reported.
                    spawn_err = Some(e);
                }
            }
        }
        let session = match pty {
            Some(s) => Arc::new(s),
            None => {
                remote.transport.revoke(&token);
                return Err(spawn_err.unwrap_or_else(|| {
                    ShellError::Pty("ssh spawn failed before the child ran".to_string())
                }));
            }
        };

        let history_id = self
            .record_history(&opts, cli, cwd, Some(vps_id), false)
            .await;
        self.sessions
            .lock()
            .expect("sessions lock poisoned")
            .insert(
                id.0.clone(),
                SessionEntry {
                    pty: Arc::clone(&session),
                    mcp_token: Some(token),
                    transport: Some(remote.transport.clone()),
                    cli: cli.binary(),
                    vps_id: Some(vps_id),
                    cwd: cwd.map(str::to_string),
                    operator: false,
                    seq: self.seq.fetch_add(1, Ordering::Relaxed),
                    history_id,
                },
            );
        self.install_reaper(id.0.clone(), &session, history_id);
        Ok(id)
    }

    /// Reap the session entry once the child exits so dead shells never
    /// pile up for the server lifetime — and, for remote shells, revoke
    /// the minted MCP token even when nobody calls `close`.
    /// `exited()` catches a child that died before this subscribe.
    fn install_reaper(&self, key: String, session: &Arc<PtySession>, history_id: Option<i64>) {
        let sessions = Arc::clone(&self.sessions);
        let history = self.inventory.shell_history();
        let session = Arc::clone(session);
        let mut rx = session.subscribe();
        tokio::spawn(async move {
            loop {
                if session.exited() {
                    break;
                }
                match rx.recv().await {
                    Ok(PtyEvent::Output(_)) | Err(RecvError::Lagged(_)) => continue,
                    Ok(PtyEvent::Exited) | Err(RecvError::Closed) => break,
                }
            }
            if let Some(entry) = sessions
                .lock()
                .expect("sessions lock poisoned")
                .remove(&key)
            {
                entry.revoke_token();
            }
            if let Some(hid) = history_id {
                let _ = history.mark_ended(hid).await;
            }
        });
    }

    /// Test hook: place an already-spawned session in the table without
    /// the reaper task `open` installs, so tests can hand
    /// `/ws/shells/{id}` a session in a chosen state (e.g. one whose
    /// child already exited).
    #[doc(hidden)]
    pub fn insert_session(&self, id: ShellId, session: Arc<PtySession>) {
        self.sessions
            .lock()
            .expect("sessions lock poisoned")
            .insert(
                id.0,
                SessionEntry {
                    pty: session,
                    mcp_token: None,
                    transport: None,
                    cli: "sh",
                    vps_id: None,
                    cwd: None,
                    operator: false,
                    seq: self.seq.fetch_add(1, Ordering::Relaxed),
                    history_id: None,
                },
            );
    }

    /// The persisted history of shells started from Remotease.
    pub fn history(&self) -> remotease_inventory::ShellHistoryStore {
        self.inventory.shell_history()
    }

    /// Every live session row, for `GET /api/shells` / `shell list`.
    /// Exited-but-unreaped rows show `exited` so a lagging reaper
    /// doesn't read as a live shell.
    pub fn list(&self) -> Vec<ShellInfo> {
        let mut rows: Vec<ShellInfo> = self
            .sessions
            .lock()
            .expect("sessions lock poisoned")
            .iter()
            .map(|(id, e)| ShellInfo {
                id: id.clone(),
                cli: e.cli.to_string(),
                vps_id: e.vps_id,
                exited: e.pty.exited(),
                cwd: e.cwd.clone(),
                operator: e.operator,
                seq: e.seq,
                history_id: e.history_id,
            })
            .collect();
        rows.sort_by_key(|r| r.seq);
        rows
    }

    /// The live session behind `id`, if still registered.
    pub fn session(&self, id: &ShellId) -> Option<Arc<PtySession>> {
        self.sessions
            .lock()
            .expect("sessions lock poisoned")
            .get(&id.0)
            .map(|e| Arc::clone(&e.pty))
    }

    /// Kill the shell's child process, drop the session, and revoke its
    /// MCP token when it is a remote shell.
    pub async fn close(&self, id: &ShellId) -> Result<(), ShellError> {
        let entry = self
            .sessions
            .lock()
            .expect("sessions lock poisoned")
            .remove(&id.0)
            .ok_or_else(|| ShellError::NotFound(id.0.clone()))?;
        entry.revoke_token();
        entry.pty.kill().await;
        if let Some(hid) = entry.history_id {
            let _ = self.inventory.shell_history().mark_ended(hid).await;
        }
        Ok(())
    }

    /// Record (or reopen) the `shell_history` row for a session that just
    /// spawned. History is best-effort: a DB error never fails a shell.
    async fn record_history(
        &self,
        opts: &OpenOpts,
        cli: CliKind,
        cwd: Option<&str>,
        vps_id: Option<i64>,
        operator: bool,
    ) -> Option<i64> {
        let store = self.inventory.shell_history();
        if let Some(id) = opts.history_id
            && matches!(store.get(id).await, Ok(Some(_)))
        {
            return store.touch(id).await.ok().map(|_| id);
        }
        let name = opts
            .name
            .clone()
            .unwrap_or_else(|| default_history_name(cli, cwd, vps_id, operator));
        store
            .record(&remotease_inventory::NewShellHistory {
                name,
                cli: cli.binary().to_string(),
                cwd: cwd.map(str::to_string),
                vps_id,
                operator,
            })
            .await
            .ok()
            .map(|r| r.id)
    }
}

fn cwd_for_display(cwd: &Path) -> String {
    cwd.to_string_lossy().into_owned()
}

fn default_history_name(
    cli: CliKind,
    cwd: Option<&str>,
    vps_id: Option<i64>,
    operator: bool,
) -> String {
    let base = cwd
        .and_then(|c| Path::new(c).file_name())
        .map(|n| n.to_string_lossy().into_owned());
    match (operator, vps_id, base) {
        (true, _, _) => format!("{} · Ask Remotease", cli.binary()),
        (_, Some(v), Some(b)) => format!("{} · box #{v} · {b}", cli.binary()),
        (_, Some(v), None) => format!("{} · box #{v}", cli.binary()),
        (_, None, Some(b)) => format!("{} · {b}", cli.binary()),
        (_, None, None) => cli.binary().to_string(),
    }
}

/// Watch a freshly spawned remote `ssh` for an early exit, up to
/// [`EARLY_EXIT_WINDOW`]. `None` means the child outlived the window —
/// a live shell. `Some(tail)` means it died inside the window and
/// carries the last bytes it printed for the error (ssh's own message,
/// e.g. the `remote port forwarding failed` warning a lost box-side
/// `-R` bind emits before `ExitOnForwardFailure` kills it). The
/// `exited()` flag check covers a child that died before `subscribe`
/// could attach; the broadcast `Exited` covers one dying mid-watch.
async fn early_exit(session: &PtySession) -> Option<String> {
    let mut rx = session.subscribe();
    let mut tail = Vec::new();
    let deadline = tokio::time::Instant::now() + EARLY_EXIT_WINDOW;
    loop {
        if session.exited() {
            while let Ok(PtyEvent::Output(chunk)) = rx.try_recv() {
                tail.extend_from_slice(&chunk);
            }
            return Some(output_tail(&tail));
        }
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Err(_) => return None,
            Ok(Ok(PtyEvent::Output(chunk))) => {
                tail.extend_from_slice(&chunk);
                if tail.len() > 8192 {
                    tail.drain(..tail.len() - 8192);
                }
            }
            Ok(Ok(PtyEvent::Exited)) | Ok(Err(RecvError::Closed)) => {
                return Some(output_tail(&tail));
            }
            Ok(Err(RecvError::Lagged(_))) => continue,
        }
    }
}

/// The printable tail of a dead child's output as an error suffix.
fn output_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    if text.is_empty() {
        String::new()
    } else {
        let start = (text.len().saturating_sub(500)..text.len())
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(0);
        format!(": {}", &text[start..])
    }
}

/// The `path` field of a capability output — a malformed reply is a
/// platform bug, surfaced as `internal`.
fn cap_path(output: &Value, cap: &str) -> Result<PathBuf, ShellError> {
    output
        .get("path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| {
            ShellError::Capability(CapabilityError::Internal(format!(
                "{cap} reply missing path"
            )))
        })
}

/// First candidate under `search_path` (or the process `PATH` when
/// `None`) that is an executable file. `names` are probed in order.
/// Blocking filesystem scan — call through `spawn_blocking`.
pub(crate) fn resolve_program(
    search_path: Option<&std::ffi::OsStr>,
    names: &[&str],
) -> Option<PathBuf> {
    let search = search_path
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&search)
        .flat_map(|dir| {
            names
                .iter()
                .copied()
                .flat_map(|name| exe_candidates(dir.as_path(), name))
                .collect::<Vec<_>>()
        })
        .find(|candidate| is_executable(candidate))
}

/// `dir/<name>` — on Windows executables carry an extension (`cmd` on
/// PATH is `cmd.exe`), so the executable spellings are probed too.
#[cfg(unix)]
fn exe_candidates(dir: &Path, name: &str) -> Vec<PathBuf> {
    vec![dir.join(name)]
}

#[cfg(not(unix))]
fn exe_candidates(dir: &Path, name: &str) -> Vec<PathBuf> {
    ["", ".exe", ".cmd", ".bat"]
        .iter()
        .map(|ext| dir.join(format!("{name}{ext}")))
        .collect()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file()
        && std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

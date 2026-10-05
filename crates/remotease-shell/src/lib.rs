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

mod context;
mod pty;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_registry::Registry;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;

pub use pty::{PtyEvent, PtySession};

/// Agentic CLIs the shell can spawn. Serialized lowercase for the
/// `POST /api/shells` request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliKind {
    Claude,
    Devin,
    Aider,
    /// Plain system shell — `sh` on unix, `pwsh`/`cmd` on Windows —
    /// always expected to exist; also the test target.
    Sh,
}

impl CliKind {
    /// The kind's canonical name, used in error messages.
    fn binary(self) -> &'static str {
        match self {
            CliKind::Claude => "claude",
            CliKind::Devin => "devin",
            CliKind::Aider => "aider",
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
    fn spawn_args(self, mcp_config: &Path) -> Vec<String> {
        let path = mcp_config.to_string_lossy().into_owned();
        match self {
            CliKind::Claude => vec!["--mcp-config".to_string(), path],
            CliKind::Aider => vec!["--mcp-servers".to_string(), path],
            CliKind::Devin | CliKind::Sh => Vec::new(),
        }
    }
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
    sessions: Arc<Mutex<HashMap<String, Arc<PtySession>>>>,
}

impl Clone for ShellManager {
    fn clone(&self) -> Self {
        Self {
            registry: self.registry.clone(),
            inventory: self.inventory.clone(),
            jobs: self.jobs.clone(),
            data_dir: self.data_dir.clone(),
            search_path: self.search_path.clone(),
            sessions: Arc::clone(&self.sessions),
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
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Replace the CLI search path (a PATH-style, platform-separated list).
    /// Tests use an empty directory to force `CliNotInstalled`.
    pub fn with_cli_search_path(mut self, search_path: OsString) -> Self {
        self.search_path = Some(search_path);
        self
    }

    /// Bootstrap the context doc + MCP fragment, then spawn `cli` under a
    /// PTY rooted at `cwd`.
    pub async fn open(&self, cli: CliKind, cwd: &Path) -> Result<ShellId, ShellError> {
        // PATH scanning and PTY spawn are blocking syscalls — keep them
        // off the runtime threads.
        let search_path = self.search_path.clone();
        let program =
            tokio::task::spawn_blocking(move || resolve_binary(search_path.as_deref(), cli))
                .await
                .map_err(|e| ShellError::Pty(format!("cli resolve task: {e}")))?
                .ok_or_else(|| ShellError::CliNotInstalled {
                    name: cli.binary().to_string(),
                    install_hint: cli.install_hint().to_string(),
                })?;

        context::write_context(&self.registry, &self.inventory, &self.jobs, &self.data_dir).await?;
        let mcp_config = context::write_mcp_config(&self.data_dir).await?;
        let context_path = self.data_dir.join(context::CONTEXT_FILE_NAME);

        let env = [
            (
                "REMOTEASE_MCP_CONFIG".to_string(),
                mcp_config.to_string_lossy().into_owned(),
            ),
            (
                "REMOTEASE_CONTEXT".to_string(),
                context_path.to_string_lossy().into_owned(),
            ),
        ];
        let args = cli.spawn_args(&mcp_config);
        let cwd = cwd.to_path_buf();
        let session =
            tokio::task::spawn_blocking(move || PtySession::spawn(&program, &args, &cwd, &env))
                .await
                .map_err(|e| ShellError::Pty(format!("pty spawn task: {e}")))??;
        let session = Arc::new(session);
        let id = ShellId(ulid::Ulid::new().to_string());
        self.sessions
            .lock()
            .expect("sessions lock poisoned")
            .insert(id.0.clone(), Arc::clone(&session));

        // Reap the entry once the child exits so dead shells never pile
        // up in the map for the server lifetime. `exited()` catches a
        // child that died before this subscribe.
        let sessions = Arc::clone(&self.sessions);
        let key = id.0.clone();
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
            sessions
                .lock()
                .expect("sessions lock poisoned")
                .remove(&key);
        });
        Ok(id)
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
            .insert(id.0, session);
    }

    /// The live session behind `id`, if still registered.
    pub fn session(&self, id: &ShellId) -> Option<Arc<PtySession>> {
        self.sessions
            .lock()
            .expect("sessions lock poisoned")
            .get(&id.0)
            .cloned()
    }

    /// Kill the shell's child process and drop the session.
    pub async fn close(&self, id: &ShellId) -> Result<(), ShellError> {
        let session = self
            .sessions
            .lock()
            .expect("sessions lock poisoned")
            .remove(&id.0)
            .ok_or_else(|| ShellError::NotFound(id.0.clone()))?;
        session.kill().await;
        Ok(())
    }
}

/// First entry under `search_path` (or the process `PATH` when `None`)
/// whose `binary` is an executable file. Blocking filesystem scan — call
/// through `spawn_blocking`.
fn resolve_binary(search_path: Option<&std::ffi::OsStr>, cli: CliKind) -> Option<PathBuf> {
    let search = search_path
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&search)
        .flat_map(|dir| {
            cli.binaries()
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

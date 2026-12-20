use std::collections::HashMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use remotease_inventory::{
    AssistantMessageState, Inventory, InventoryError, PAGE_CHAT_MESSAGE_MAX_CHARS, PageChatMessage,
    PageChatRole, PageChatSession,
};
use remotease_jobs::Jobs;
use remotease_mcp::McpHttpTransport;
use remotease_registry::{Actor, Registry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command as TokioCommand};
use tokio::sync::{Mutex, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::sandbox::Policy;

#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    #[error(
        "Claude Code must be authenticated with a Claude.ai subscription; run `claude auth login` and try again."
    )]
    SubscriptionRequired,
    #[error(
        "could not check Claude Code authentication; ensure the CLI is installed and run `claude auth login`."
    )]
    AuthStatus(#[source] std::io::Error),
    #[error("page key is not supported")]
    InvalidPageKey,
    #[error("stored page workspace does not match its page key")]
    InvalidWorkspace,
    #[error("inventory error: {0}")]
    Inventory(#[from] InventoryError),
    #[error("shell context error: {0}")]
    Shell(#[from] crate::ShellError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("chat worker failed")]
    Worker(#[source] tokio::task::JoinError),
    #[error("Claude Code CLI is not installed; install it and run `claude auth login`.")]
    CliNotInstalled,
    #[error("a chat generation is already active for this page")]
    Busy,
    #[error("this turn id has already been submitted")]
    DuplicateTurn,
    #[error("this turn cannot be retried")]
    NotRetryable,
    #[error("turn id is invalid")]
    InvalidTurnId,
    #[error("message must contain 1 to {PAGE_CHAT_MESSAGE_MAX_CHARS} characters")]
    InvalidMessage,
    #[error("chat generation was stopped")]
    Stopped,
    #[error("Claude process failed to start")]
    ProcessStart(#[source] std::io::Error),
    #[error(
        "page chat requires the Linux Landlock sandbox; restart Remotease on a kernel with Landlock support"
    )]
    SandboxUnavailable,
}

const AUTH_OVERRIDE_PREFIXES: &[&str] = &[
    "ANTHROPIC_",
    "AWS_",
    "AZURE_",
    "CLAUDE_CODE_API_KEY_",
    "CLAUDE_CODE_OAUTH_",
    "CLAUDE_CODE_USE_",
    "CLOUDSDK_",
    "CLOUD_ML_",
    "GCP_",
    "GOOGLE_",
];

const MAX_REBUILT_CONTEXT_CHARS: usize = 32_000;

pub fn subscription_env() -> Vec<(OsString, Option<OsString>)> {
    subscription_env_from(std::env::vars_os())
}

fn subscription_env_from(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, Option<OsString>)> {
    vars.into_iter()
        .map(|(key, value)| {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if AUTH_OVERRIDE_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                (key, None)
            } else {
                (key, Some(value))
            }
        })
        .collect()
}

fn apply_subscription_env(command: &mut Command, env: &[(OsString, Option<OsString>)]) {
    command.env_clear();
    for (key, value) in env {
        match value {
            Some(value) => {
                command.env(key, value);
            }
            None => {
                command.env_remove(key);
            }
        }
    }
}

fn apply_subscription_env_tokio(command: &mut TokioCommand, env: &[(OsString, Option<OsString>)]) {
    command.env_clear();
    for (key, value) in env {
        match value {
            Some(value) => {
                command.env(key, value);
            }
            None => {
                command.env_remove(key);
            }
        }
    }
}

fn set_env(env: &mut Vec<(OsString, Option<OsString>)>, key: OsString, value: Option<OsString>) {
    if let Some((_, existing)) = env.iter_mut().find(|(name, _)| name == &key) {
        *existing = value;
    } else {
        env.push((key, value));
    }
}

fn check_subscription_auth(
    claude: &Path,
    env: &[(OsString, Option<OsString>)],
    sandbox: Option<&SandboxInvocation>,
) -> Result<(), ChatError> {
    let (program, args) = sandboxed_command(
        claude,
        vec![OsString::from("auth"), OsString::from("status")],
        sandbox,
    );
    let mut command = Command::new(program);
    command.args(args);
    if sandbox.is_some() {
        command.current_dir("/usr");
    }
    apply_subscription_env(&mut command, env);
    let output = command.output().map_err(ChatError::AuthStatus)?;
    if !output.status.success() {
        return Err(ChatError::SubscriptionRequired);
    }
    let status: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|_| ChatError::SubscriptionRequired)?;
    if status.get("authMethod").and_then(serde_json::Value::as_str) == Some("claude.ai") {
        Ok(())
    } else {
        Err(ChatError::SubscriptionRequired)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatEvent {
    Delta { text: String },
    Done,
    Error { message: String },
}

fn stream_event(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    let event = if value.get("type").and_then(Value::as_str) == Some("stream_event") {
        value.get("event")?
    } else {
        &value
    };
    if event.get("type").and_then(Value::as_str) != Some("content_block_delta")
        || event.get("delta")?.get("type").and_then(Value::as_str) != Some("text_delta")
    {
        return None;
    }
    event
        .get("delta")?
        .get("text")?
        .as_str()
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatPageKey {
    Inventory,
    Import,
    Marketplace,
    Dev,
    Fleet,
    Plugins,
    Vms,
    Jobs,
    Terminal,
    Activity,
    Backlog,
}

impl ChatPageKey {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "inventory" => Self::Inventory,
            "import" => Self::Import,
            "marketplace" => Self::Marketplace,
            "dev" => Self::Dev,
            "fleet" => Self::Fleet,
            "plugins" => Self::Plugins,
            "vms" => Self::Vms,
            "jobs" => Self::Jobs,
            "terminal" => Self::Terminal,
            "activity" => Self::Activity,
            "backlog" => Self::Backlog,
            _ => return None,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inventory => "inventory",
            Self::Import => "import",
            Self::Marketplace => "marketplace",
            Self::Dev => "dev",
            Self::Fleet => "fleet",
            Self::Plugins => "plugins",
            Self::Vms => "vms",
            Self::Jobs => "jobs",
            Self::Terminal => "terminal",
            Self::Activity => "activity",
            Self::Backlog => "backlog",
        }
    }
}

pub struct ClaudeInvocation;

impl ClaudeInvocation {
    pub fn new_session_id() -> String {
        let mut bytes: [u8; 16] = rand::random();
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let encoded: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        format!(
            "{}-{}-{}-{}-{}",
            &encoded[0..8],
            &encoded[8..12],
            &encoded[12..16],
            &encoded[16..20],
            &encoded[20..32]
        )
    }

    pub fn args(
        session_id: &str,
        resume: bool,
        prompt: &str,
        mcp_config: &Path,
        system_prompt: &str,
    ) -> Vec<OsString> {
        let mut args = vec![
            OsString::from("-p"),
            OsString::from(prompt),
            OsString::from("--output-format"),
            OsString::from("stream-json"),
            OsString::from("--verbose"),
            OsString::from("--include-partial-messages"),
            OsString::from(if resume { "--resume" } else { "--session-id" }),
            OsString::from(session_id),
            OsString::from("--mcp-config"),
            mcp_config.as_os_str().to_owned(),
            OsString::from("--strict-mcp-config"),
            OsString::from("--tools"),
            OsString::new(),
            OsString::from("--allowedTools"),
            OsString::from("mcp__remotease"),
            OsString::from("--setting-sources"),
            OsString::from("local"),
            OsString::from("--append-system-prompt"),
            OsString::from(system_prompt),
        ];
        args.shrink_to_fit();
        args
    }
}

#[derive(Clone)]
struct SandboxInvocation {
    launcher: PathBuf,
    policy: Policy,
}

fn sandboxed_command(
    program: &Path,
    args: Vec<OsString>,
    sandbox: Option<&SandboxInvocation>,
) -> (PathBuf, Vec<OsString>) {
    let Some(sandbox) = sandbox else {
        return (program.to_path_buf(), args);
    };

    let mut wrapped = vec![OsString::from("sandbox-exec")];
    wrapped.extend(sandbox.policy.to_args().into_iter().map(OsString::from));
    wrapped.push(OsString::from("--"));
    wrapped.push(program.as_os_str().to_owned());
    wrapped.extend(args);
    (sandbox.launcher.clone(), wrapped)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageChatConversation {
    pub page: ChatPageKey,
    pub messages: Vec<PageChatMessage>,
    pub generation_active: bool,
}

struct ActiveGeneration {
    cancel: CancellationToken,
    child: Mutex<Option<Child>>,
    finished: watch::Receiver<bool>,
}

/// Whether Ask AI can work: the CLI is present and signed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ClaudeStatus {
    pub installed: bool,
    pub logged_in: bool,
}

#[derive(Clone)]
pub struct PageChatManager {
    inventory: Inventory,
    registry: Registry,
    jobs: Jobs,
    transport: McpHttpTransport,
    api_bind: SocketAddr,
    data_dir: PathBuf,
    search_path: Option<OsString>,
    #[cfg(target_os = "linux")]
    sandbox_launcher: Option<PathBuf>,
    active: Arc<Mutex<HashMap<ChatPageKey, Arc<ActiveGeneration>>>>,
}

struct ResolvedClaude {
    path: PathBuf,
    search_path: OsString,
    env: Vec<(OsString, Option<OsString>)>,
}

impl PageChatManager {
    pub fn new(
        inventory: Inventory,
        registry: Registry,
        jobs: Jobs,
        transport: McpHttpTransport,
        api_bind: SocketAddr,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            inventory,
            registry,
            jobs,
            transport,
            api_bind,
            data_dir,
            search_path: None,
            #[cfg(target_os = "linux")]
            sandbox_launcher: None,
            active: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_cli_search_path(mut self, search_path: OsString) -> Self {
        self.search_path = Some(search_path);
        self
    }

    #[cfg(target_os = "linux")]
    pub fn with_sandbox_launcher(mut self, launcher: PathBuf) -> Self {
        self.sandbox_launcher = Some(launcher);
        self
    }

    /// Is the Claude Code CLI installed and signed in with a Claude.ai
    /// subscription? Same checks a chat turn makes first, reported instead of
    /// raised, so the UI can offer a setup path before the user types.
    pub async fn claude_status(&self) -> ClaudeStatus {
        let claude = match self.resolve_claude() {
            Ok(c) => c,
            Err(_) => {
                return ClaudeStatus {
                    installed: false,
                    logged_in: false,
                };
            }
        };
        let auth_workspace = std::env::temp_dir().join(format!(
            "remotease-chat-auth-{}",
            ClaudeInvocation::new_session_id()
        ));
        let Ok(sandbox) = self.sandbox_invocation(&auth_workspace) else {
            return ClaudeStatus {
                installed: true,
                logged_in: false,
            };
        };
        let logged_in = tokio::task::spawn_blocking(move || {
            check_subscription_auth(&claude.path, &claude.env, sandbox.as_ref()).is_ok()
        })
        .await
        .unwrap_or(false);
        ClaudeStatus {
            installed: true,
            logged_in,
        }
    }

    pub async fn load(&self, page: ChatPageKey) -> Result<PageChatConversation, ChatError> {
        let active = self.active.lock().await;
        let generation_active = active.contains_key(&page);
        let store = self.inventory.page_chat();
        if !generation_active {
            store.interrupt_streaming(page.as_str()).await?;
        }
        Ok(PageChatConversation {
            page,
            messages: store.messages(page.as_str()).await?,
            generation_active,
        })
    }

    pub async fn send(
        &self,
        page: ChatPageKey,
        turn_id: String,
        content: String,
    ) -> Result<mpsc::Receiver<ChatEvent>, ChatError> {
        validate_turn_id(&turn_id)?;
        validate_message(&content)?;
        self.start_turn(page, turn_id, Some(content)).await
    }

    pub async fn retry(
        &self,
        page: ChatPageKey,
        turn_id: String,
    ) -> Result<mpsc::Receiver<ChatEvent>, ChatError> {
        validate_turn_id(&turn_id)?;
        self.start_turn(page, turn_id, None).await
    }

    async fn start_turn(
        &self,
        page: ChatPageKey,
        turn_id: String,
        content: Option<String>,
    ) -> Result<mpsc::Receiver<ChatEvent>, ChatError> {
        let (finished_tx, finished_rx) = watch::channel(false);
        let generation = Arc::new(ActiveGeneration {
            cancel: CancellationToken::new(),
            child: Mutex::new(None),
            finished: finished_rx,
        });
        {
            let mut active = self.active.lock().await;
            if active.contains_key(&page) {
                return Err(ChatError::Busy);
            }
            self.inventory
                .page_chat()
                .interrupt_streaming(page.as_str())
                .await?;
            active.insert(page, generation.clone());
        }

        match self
            .start_turn_inner(
                page,
                &turn_id,
                content,
                generation.clone(),
                finished_tx.clone(),
            )
            .await
        {
            Ok(receiver) => Ok(receiver),
            Err(error) => {
                remove_active(&self.active, page, &generation).await;
                let _ = finished_tx.send(true);
                Err(error)
            }
        }
    }

    async fn start_turn_inner(
        &self,
        page: ChatPageKey,
        turn_id: &str,
        content: Option<String>,
        generation: Arc<ActiveGeneration>,
        finished_tx: watch::Sender<bool>,
    ) -> Result<mpsc::Receiver<ChatEvent>, ChatError> {
        let claude = self.resolve_claude()?;
        let auth_workspace = std::env::temp_dir().join(format!(
            "remotease-chat-auth-{}",
            ClaudeInvocation::new_session_id()
        ));
        let auth_sandbox = self.sandbox_invocation(&auth_workspace)?;
        let auth_cli = claude.path.clone();
        let auth_env = claude.env.clone();
        tokio::task::spawn_blocking(move || {
            check_subscription_auth(&auth_cli, &auth_env, auth_sandbox.as_ref())
        })
        .await
        .map_err(ChatError::Worker)??;
        if generation.cancel.is_cancelled() {
            return Err(ChatError::Stopped);
        }

        let mut session = self.prepare_session(page).await?;
        let process_sandbox = self.sandbox_invocation(Path::new(&session.workspace))?;
        let store = self.inventory.page_chat();
        let previous_messages = store.messages(page.as_str()).await?;
        if !session.context_initialized
            && previous_messages
                .iter()
                .any(|message| message.role == PageChatRole::Assistant)
        {
            session.claude_session_id = ClaudeInvocation::new_session_id();
            store
                .update_session(
                    page.as_str(),
                    &session.claude_session_id,
                    &session.workspace,
                    false,
                )
                .await?;
        }
        let (resume, prompt) = if let Some(content) = content {
            let (_, inserted) = store.record_user(page.as_str(), turn_id, &content).await?;
            if !inserted {
                return Err(ChatError::DuplicateTurn);
            }
            let prompt = if session.context_initialized {
                content
            } else {
                build_context_prompt(&previous_messages, turn_id, &content)
            };
            (session.context_initialized, prompt)
        } else {
            let messages = store.messages(page.as_str()).await?;
            let has_user = messages
                .iter()
                .any(|message| message.turn_id == turn_id && message.role == PageChatRole::User);
            let last_assistant = messages.iter().rev().find(|message| {
                message.turn_id == turn_id && message.role == PageChatRole::Assistant
            });
            if !has_user
                || !last_assistant.is_some_and(|message| {
                    matches!(
                        message.state,
                        AssistantMessageState::Failed | AssistantMessageState::Interrupted
                    )
                })
            {
                return Err(ChatError::NotRetryable);
            }
            let prompt = messages
                .iter()
                .find(|message| message.turn_id == turn_id && message.role == PageChatRole::User)
                .map(|message| message.content.clone())
                .ok_or(ChatError::NotRetryable)?;
            let prompt = if session.context_initialized {
                prompt
            } else {
                build_context_prompt(&messages, turn_id, &prompt)
            };
            (session.context_initialized, prompt)
        };

        let assistant = store.begin_assistant(page.as_str(), turn_id).await?;
        let brief = match self.page_brief(page).await {
            Ok(brief) => brief,
            Err(error) => {
                let _ = store
                    .finish_assistant(assistant.id, AssistantMessageState::Failed)
                    .await;
                return Err(error);
            }
        };
        let mcp_config = match self.create_mcp_config(&session).await {
            Ok(config) => config,
            Err(error) => {
                let _ = store
                    .finish_assistant(assistant.id, AssistantMessageState::Failed)
                    .await;
                return Err(error);
            }
        };
        let args = ClaudeInvocation::args(
            &session.claude_session_id,
            resume,
            &prompt,
            &mcp_config.path,
            &brief,
        );

        let (program, args) = sandboxed_command(&claude.path, args, process_sandbox.as_ref());
        let mut command = TokioCommand::new(program);
        command
            .args(args)
            .current_dir(&session.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        apply_subscription_env_tokio(&mut command, &claude.env);
        command.env("PATH", &claude.search_path);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let _ = store
                    .finish_assistant(assistant.id, AssistantMessageState::Failed)
                    .await;
                return Err(ChatError::ProcessStart(error));
            }
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill().await;
            let _ = store
                .finish_assistant(assistant.id, AssistantMessageState::Failed)
                .await;
            return Err(ChatError::ProcessStart(std::io::Error::other(
                "Claude stdout was not piped",
            )));
        };
        *generation.child.lock().await = Some(child);

        let (sender, receiver) = mpsc::channel(32);
        tokio::spawn(run_generation(GenerationTask {
            page,
            assistant_id: assistant.id,
            stdout,
            generation,
            store,
            events: sender,
            active: self.active.clone(),
            finished: finished_tx,
            mcp_config,
        }));
        Ok(receiver)
    }

    pub async fn stop(&self, page: ChatPageKey) -> Result<bool, ChatError> {
        let generation = self.active.lock().await.get(&page).cloned();
        let Some(generation) = generation else {
            return Ok(false);
        };
        generation.cancel.cancel();
        terminate_generation(&generation).await;
        let mut finished = generation.finished.clone();
        while !*finished.borrow() {
            if finished.changed().await.is_err() {
                break;
            }
        }
        Ok(true)
    }

    fn resolve_claude(&self) -> Result<ResolvedClaude, ChatError> {
        let base = self
            .search_path
            .clone()
            .or_else(|| std::env::var_os("PATH"));
        let effective_path = crate::cli_search_path(&self.data_dir, base);
        let claude = crate::resolve_program(Some(&effective_path), &["claude"])
            .ok_or(ChatError::CliNotInstalled)?;
        let mut env = subscription_env();
        set_env(
            &mut env,
            OsString::from("PATH"),
            Some(effective_path.clone()),
        );
        Ok(ResolvedClaude {
            path: claude,
            search_path: effective_path,
            env,
        })
    }

    fn sandbox_invocation(&self, workspace: &Path) -> Result<Option<SandboxInvocation>, ChatError> {
        #[cfg(target_os = "linux")]
        {
            let launcher = self
                .sandbox_launcher
                .as_ref()
                .ok_or(ChatError::SandboxUnavailable)?
                .canonicalize()
                .map_err(|_| ChatError::SandboxUnavailable)?;
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or(ChatError::SandboxUnavailable)?
                .canonicalize()
                .map_err(|_| ChatError::SandboxUnavailable)?;
            let data_dir = self
                .data_dir
                .canonicalize()
                .map_err(|_| ChatError::SandboxUnavailable)?;
            let workspace = if workspace.exists() {
                confined_sandbox_workspace(&data_dir, workspace)?
            } else {
                workspace.to_path_buf()
            };
            let runtime = data_dir.join(format!(
                ".page-chat-unused-runtime-{}",
                ClaudeInvocation::new_session_id()
            ));
            let policy = Policy::for_agent(&home, &data_dir, &workspace, &runtime);
            Ok(Some(SandboxInvocation { launcher, policy }))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = workspace;
            Ok(None)
        }
    }

    pub async fn page_brief(&self, page: ChatPageKey) -> Result<String, ChatError> {
        let context = crate::context::render(&self.registry, &self.inventory, &self.jobs).await?;
        let actor = Actor::Agent(format!("page-chat:{}", page.as_str()));
        let catalog = self.registry.list(&actor);
        let brief = crate::operator::render_brief(&catalog, &context);
        Ok(format!(
            "## Current Remotease page\n\n`{}`\n\n{}",
            page.as_str(),
            brief
        ))
    }

    async fn prepare_session(&self, page: ChatPageKey) -> Result<PageChatSession, ChatError> {
        let store = self.inventory.page_chat();
        let workspace = self.workspace_path(page);
        create_private_dir(&self.data_dir.join("page-chat")).await?;
        create_private_dir(&workspace).await?;

        let mut session = match store.get(page.as_str()).await? {
            Some(session) => session,
            None => {
                let session_id = ClaudeInvocation::new_session_id();
                store
                    .get_or_create(page.as_str(), &session_id, &workspace.to_string_lossy())
                    .await?
            }
        };
        if Path::new(&session.workspace) != workspace.as_path() {
            session.claude_session_id = ClaudeInvocation::new_session_id();
            session.workspace = workspace.to_string_lossy().into_owned();
            session.context_initialized = false;
            store
                .update_session(
                    page.as_str(),
                    &session.claude_session_id,
                    &session.workspace,
                    false,
                )
                .await?;
        }
        Ok(session)
    }

    async fn create_mcp_config(
        &self,
        session: &PageChatSession,
    ) -> Result<McpInvocationConfig, ChatError> {
        let page = ChatPageKey::parse(&session.page_key).ok_or(ChatError::InvalidPageKey)?;
        let workspace = self.workspace_path(page);
        if Path::new(&session.workspace) != workspace.as_path() {
            return Err(ChatError::InvalidWorkspace);
        }
        create_private_dir(&workspace).await?;
        McpInvocationConfig::create(
            &workspace,
            &self.transport,
            self.api_bind,
            &format!("page-chat:{}", session.claude_session_id),
        )
        .await
    }

    fn workspace_path(&self, page: ChatPageKey) -> PathBuf {
        self.data_dir.join("page-chat").join(page.as_str())
    }
}

struct McpInvocationConfig {
    path: PathBuf,
    token: String,
    transport: McpHttpTransport,
}

impl McpInvocationConfig {
    async fn create(
        workspace: &Path,
        transport: &McpHttpTransport,
        api_bind: SocketAddr,
        actor: &str,
    ) -> Result<Self, ChatError> {
        let token = transport.mint(actor);
        let path = workspace.join(format!(
            ".remotease-mcp-{}.json",
            ClaudeInvocation::new_session_id()
        ));
        let document = json!({
            "mcpServers": {
                "remotease": {
                    "type": "http",
                    "url": format!("http://{api_bind}/mcp/{token}")
                }
            }
        });
        let bytes = match serde_json::to_vec(&document) {
            Ok(bytes) => bytes,
            Err(error) => {
                transport.revoke(&token);
                return Err(ChatError::Json(error));
            }
        };

        let write_path = path.clone();
        let write_result = tokio::task::spawn_blocking(move || {
            use std::io::Write;

            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(write_path)?;
            file.write_all(&bytes)
        })
        .await;
        match write_result {
            Ok(Ok(())) => Ok(Self {
                path,
                token,
                transport: transport.clone(),
            }),
            Ok(Err(error)) => {
                transport.revoke(&token);
                let _ = std::fs::remove_file(path);
                Err(ChatError::Io(error))
            }
            Err(error) => {
                transport.revoke(&token);
                let _ = std::fs::remove_file(path);
                Err(ChatError::Worker(error))
            }
        }
    }
}

impl Drop for McpInvocationConfig {
    fn drop(&mut self) {
        self.transport.revoke(&self.token);
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn create_private_dir(path: &Path) -> Result<(), ChatError> {
    tokio::fs::create_dir_all(path).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
    }
    Ok(())
}

fn validate_turn_id(turn_id: &str) -> Result<(), ChatError> {
    if !turn_id.is_empty()
        && turn_id.len() <= 64
        && turn_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        Ok(())
    } else {
        Err(ChatError::InvalidTurnId)
    }
}

fn build_context_prompt(
    messages: &[PageChatMessage],
    current_turn_id: &str,
    current_prompt: &str,
) -> String {
    let mut latest_attempts = HashMap::new();
    for message in messages {
        if message.role == PageChatRole::Assistant {
            latest_attempts.insert(message.turn_id.as_str(), message.attempt);
        }
    }

    let history = messages
        .iter()
        .filter(|message| message.turn_id != current_turn_id)
        .filter_map(|message| match message.role {
            PageChatRole::User => Some(format!("User: {}", message.content)),
            PageChatRole::Assistant
                if latest_attempts.get(message.turn_id.as_str()) == Some(&message.attempt)
                    && !message.content.is_empty() =>
            {
                Some(format!("Claude: {}", message.content))
            }
            PageChatRole::Assistant => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if history.is_empty() {
        return current_prompt.to_owned();
    }

    let history_chars = history.chars().count();
    let history = if history_chars > MAX_REBUILT_CONTEXT_CHARS {
        let recent = history
            .chars()
            .skip(history_chars - MAX_REBUILT_CONTEXT_CHARS)
            .collect::<String>();
        format!("[Earlier conversation truncated]\n{recent}")
    } else {
        history
    };
    format!(
        "Prior conversation for context only:\n{history}\n\nCurrent user message:\n{current_prompt}"
    )
}

#[cfg(any(target_os = "linux", test))]
fn confined_sandbox_workspace(data_dir: &Path, workspace: &Path) -> Result<PathBuf, ChatError> {
    let data_dir = data_dir
        .canonicalize()
        .map_err(|_| ChatError::SandboxUnavailable)?;
    let workspace = workspace
        .canonicalize()
        .map_err(|_| ChatError::SandboxUnavailable)?;
    if workspace.starts_with(data_dir) {
        Ok(workspace)
    } else {
        Err(ChatError::SandboxUnavailable)
    }
}

fn validate_message(content: &str) -> Result<(), ChatError> {
    let length = content.chars().count();
    if content.trim().is_empty() || length > PAGE_CHAT_MESSAGE_MAX_CHARS {
        Err(ChatError::InvalidMessage)
    } else {
        Ok(())
    }
}

async fn remove_active(
    active: &Mutex<HashMap<ChatPageKey, Arc<ActiveGeneration>>>,
    page: ChatPageKey,
    generation: &Arc<ActiveGeneration>,
) {
    let mut active = active.lock().await;
    if active
        .get(&page)
        .is_some_and(|current| Arc::ptr_eq(current, generation))
    {
        active.remove(&page);
    }
}

async fn terminate_generation(generation: &ActiveGeneration) {
    let mut child = generation.child.lock().await;
    if let Some(child) = child.as_mut() {
        terminate_child(child).await;
    }
    child.take();
}

async fn terminate_child(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            // The CLI runs in its own process group so stop/disconnect also
            // terminates any helper processes it may have started.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGTERM);
            }
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            let _ = child.wait().await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill().await;
    }
}

async fn wait_for_child(generation: &ActiveGeneration) -> Option<std::process::ExitStatus> {
    let mut child_slot = generation.child.lock().await;
    let child = child_slot.as_mut()?;
    let status = tokio::select! {
        status = child.wait() => status.ok(),
        _ = generation.cancel.cancelled() => None,
    };
    child_slot.take();
    status
}

struct GenerationTask {
    page: ChatPageKey,
    assistant_id: i64,
    stdout: tokio::process::ChildStdout,
    generation: Arc<ActiveGeneration>,
    store: remotease_inventory::PageChatStore,
    events: mpsc::Sender<ChatEvent>,
    active: Arc<Mutex<HashMap<ChatPageKey, Arc<ActiveGeneration>>>>,
    finished: watch::Sender<bool>,
    mcp_config: McpInvocationConfig,
}

async fn run_generation(task: GenerationTask) {
    let GenerationTask {
        page,
        assistant_id,
        stdout,
        generation,
        store,
        events,
        active,
        finished,
        mcp_config,
    } = task;
    const MAX_EVENT_LINE_BYTES: usize = 1_000_000;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut interrupted = false;
    let mut failed = false;
    // The browser may leave the page (or close) while the answer is still
    // being written. That must not throw the answer away: once the event
    // receiver is gone the generation keeps running, still persisting every
    // delta, and the next `load` shows the finished text. Only an explicit
    // stop (`generation.cancel`) interrupts it.
    let mut detached = false;

    loop {
        line.clear();
        let read = tokio::select! {
            _ = generation.cancel.cancelled() => {
                interrupted = true;
                break;
            }
            read = reader.read_line(&mut line) => read,
        };
        match read {
            Ok(0) => break,
            Ok(_) if line.len() > MAX_EVENT_LINE_BYTES => {
                failed = true;
                break;
            }
            Ok(_) => {
                if let Some(text) = stream_event(&line) {
                    if store.append_assistant(assistant_id, &text).await.is_err() {
                        failed = true;
                        break;
                    }
                    if !detached {
                        tokio::select! {
                            result = events.send(ChatEvent::Delta { text }) => {
                                if result.is_err() {
                                    detached = true;
                                }
                            }
                            _ = generation.cancel.cancelled() => {
                                interrupted = true;
                                break;
                            }
                        }
                    }
                }
            }
            Err(_) => {
                failed = true;
                break;
            }
        }
    }

    if interrupted || failed {
        terminate_generation(&generation).await;
    }
    let status = if !interrupted && !failed {
        wait_for_child(&generation).await
    } else {
        None
    };
    if generation.cancel.is_cancelled() {
        interrupted = true;
    }
    let state = if interrupted {
        AssistantMessageState::Interrupted
    } else if failed || !status.is_some_and(|status| status.success()) {
        AssistantMessageState::Failed
    } else {
        AssistantMessageState::Complete
    };
    let assistant_finished = store.finish_assistant(assistant_id, state).await.is_ok();
    if assistant_finished && state == AssistantMessageState::Complete {
        let _ = store.mark_context_initialized(page.as_str()).await;
    }
    match state {
        AssistantMessageState::Complete => {
            let _ = events.send(ChatEvent::Done).await;
        }
        AssistantMessageState::Failed => {
            let _ = events
                .send(ChatEvent::Error {
                    message: "Claude Code failed to complete this response.".into(),
                })
                .await;
        }
        AssistantMessageState::Interrupted => {
            let _ = events
                .send(ChatEvent::Error {
                    message: "Generation stopped.".into(),
                })
                .await;
        }
        AssistantMessageState::Streaming => unreachable!(),
    }

    drop(mcp_config);
    remove_active(&active, page, &generation).await;
    let _ = finished.send(true);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use super::{
        AssistantMessageState, ChatError, ChatEvent, ChatPageKey, ClaudeInvocation,
        MAX_REBUILT_CONTEXT_CHARS, PageChatManager, PageChatRole, SandboxInvocation,
        build_context_prompt, check_subscription_auth, confined_sandbox_workspace,
        sandboxed_command, stream_event, subscription_env, subscription_env_from,
    };
    use crate::sandbox::Policy;
    use remotease_inventory::{Inventory, NewVps, PAGE_CHAT_MESSAGE_MAX_CHARS, PageChatMessage};
    use remotease_jobs::Jobs;
    use remotease_mcp::McpHttpTransport;
    use remotease_registry::Registry;
    use remotease_secrets::{SecretKind, SecretStore, SecretString};

    #[test]
    fn page_key_round_trips_every_supported_view() {
        let keys = [
            (ChatPageKey::Inventory, "inventory"),
            (ChatPageKey::Import, "import"),
            (ChatPageKey::Marketplace, "marketplace"),
            (ChatPageKey::Dev, "dev"),
            (ChatPageKey::Fleet, "fleet"),
            (ChatPageKey::Plugins, "plugins"),
            (ChatPageKey::Vms, "vms"),
            (ChatPageKey::Jobs, "jobs"),
            (ChatPageKey::Terminal, "terminal"),
            (ChatPageKey::Activity, "activity"),
            (ChatPageKey::Backlog, "backlog"),
        ];

        for (key, serialized) in keys {
            assert_eq!(key.as_str(), serialized);
            assert_eq!(
                serde_json::from_str::<ChatPageKey>(&format!("\"{serialized}\"")).unwrap(),
                key
            );
        }
    }

    #[test]
    fn page_key_rejects_unknown_and_path_shaped_values() {
        for invalid in [
            "",
            "unknown",
            "Inventory",
            "../inventory",
            "inventory/..",
            "/etc/passwd",
        ] {
            assert!(
                serde_json::from_value::<ChatPageKey>(serde_json::Value::String(
                    invalid.to_string()
                ))
                .is_err(),
                "accepted invalid page key {invalid:?}"
            );
        }
    }

    #[test]
    fn invocation_starts_a_restricted_streaming_session() {
        let session_id = ClaudeInvocation::new_session_id();
        assert_eq!(session_id.len(), 36);
        assert_eq!(session_id.as_bytes()[14], b'4');
        assert!(matches!(
            session_id.as_bytes()[19],
            b'8' | b'9' | b'a' | b'b'
        ));

        let prompt = "show me the fleet";
        let brief = "Remotease fleet context";
        let config = Path::new("/private/chat/fleet/mcp.json");
        let args = ClaudeInvocation::args(&session_id, false, prompt, config, brief);

        for expected in [
            "-p",
            prompt,
            "--session-id",
            session_id.as_str(),
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--mcp-config",
            config.to_str().unwrap(),
            "--strict-mcp-config",
            "--tools",
            "",
            "--allowedTools",
            "mcp__remotease",
            "--setting-sources",
            "local",
            "--append-system-prompt",
            brief,
        ] {
            assert!(
                args.contains(&OsString::from(expected)),
                "missing argument {expected:?} from {args:?}"
            );
        }
    }

    #[test]
    fn resumed_invocation_uses_only_the_saved_session_id() {
        let session_id = "00000000-0000-4000-8000-000000000001";
        let args = ClaudeInvocation::args(
            session_id,
            true,
            "continue",
            Path::new("/private/chat/jobs/mcp.json"),
            "Jobs context",
        );

        assert!(args.contains(&OsString::from("--resume")));
        assert!(args.contains(&OsString::from(session_id)));
        assert!(!args.contains(&OsString::from("--session-id")));
    }

    #[test]
    fn invocation_keeps_special_prompt_text_in_one_argument() {
        let prompt = "quotes ' \"\n$HOME; $(touch /tmp/nope) && *";
        let args = ClaudeInvocation::args(
            "00000000-0000-4000-8000-000000000001",
            false,
            prompt,
            Path::new("/private/chat/dev/mcp.json"),
            "Development context",
        );
        let prompt_flag = args.iter().position(|arg| arg == "-p").unwrap();

        assert_eq!(args[prompt_flag + 1], OsString::from(prompt));
    }

    #[test]
    fn sandbox_invocation_preserves_policy_and_cli_arguments() {
        let sandbox = SandboxInvocation {
            launcher: PathBuf::from("/usr/bin/remotease"),
            policy: Policy {
                read_only: vec![PathBuf::from("/usr")],
                read_write: vec![PathBuf::from("/data/page-chat/fleet")],
            },
        };
        let (program, args) = sandboxed_command(
            Path::new("/usr/local/bin/claude"),
            vec![OsString::from("-p"), OsString::from("hello")],
            Some(&sandbox),
        );

        assert_eq!(program, PathBuf::from("/usr/bin/remotease"));
        assert_eq!(args[0], OsString::from("sandbox-exec"));
        assert!(args.windows(2).any(|pair| {
            pair == [
                OsString::from("--rw"),
                OsString::from("/data/page-chat/fleet"),
            ]
        }));
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(
            args[separator + 1..],
            [
                OsString::from("/usr/local/bin/claude"),
                OsString::from("-p"),
                OsString::from("hello"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_workspace_rejects_a_symlink_outside_the_data_directory() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("remotease");
        let workspace = data_dir.join("page-chat/fleet");
        let outside = directory.path().join("outside");
        std::fs::create_dir_all(workspace.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, &workspace).unwrap();

        assert!(confined_sandbox_workspace(&data_dir, &workspace).is_err());
    }

    #[test]
    fn subscription_environment_removes_alternate_provider_credentials() {
        let supplied = [
            ("PATH", "/usr/bin"),
            ("ANTHROPIC_API_KEY", "api-key"),
            ("ANTHROPIC_AUTH_TOKEN", "bearer"),
            ("ANTHROPIC_BASE_URL", "https://gateway.invalid"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "oauth-token"),
            ("CLAUDE_CODE_API_KEY_HELPER", "/tmp/key-helper"),
            ("AWS_ACCESS_KEY_ID", "aws-key"),
            ("AWS_SECRET_ACCESS_KEY", "aws-secret"),
            ("ANTHROPIC_VERTEX_PROJECT_ID", "project"),
            ("CLOUD_ML_REGION", "us-central1"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "/tmp/gcp.json"),
            ("AZURE_CLIENT_SECRET", "azure-secret"),
        ]
        .into_iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)));
        let filtered = subscription_env_from(supplied);

        for removed in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_API_KEY_HELPER",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "ANTHROPIC_VERTEX_PROJECT_ID",
            "CLOUD_ML_REGION",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "AZURE_CLIENT_SECRET",
        ] {
            assert!(
                filtered
                    .iter()
                    .any(|(key, value)| key == removed && value.is_none()),
                "child environment did not remove {removed}"
            );
        }
        assert!(filtered.iter().any(|(key, value)| {
            key == "PATH" && value.as_deref() == Some(std::ffi::OsStr::new("/usr/bin"))
        }));
    }

    #[test]
    fn subscription_environment_does_not_mutate_the_parent() {
        let before = std::env::vars_os().collect::<HashMap<_, _>>();
        let _ = subscription_env();
        let after = std::env::vars_os().collect::<HashMap<_, _>>();

        assert_eq!(after, before);
    }

    #[cfg(unix)]
    fn fake_claude(directory: &Path, output: &str, exit_code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let executable = directory.join(format!("claude-{exit_code}"));
        std::fs::write(
            &executable,
            format!("#!/bin/sh\nprintf '%s' '{output}'\nexit {exit_code}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        executable
    }

    #[cfg(unix)]
    #[test]
    fn subscription_auth_accepts_only_claude_ai() {
        let directory = tempfile::tempdir().unwrap();
        let executable = fake_claude(directory.path(), r#"{"authMethod":"claude.ai"}"#, 0);

        assert!(check_subscription_auth(&executable, &[], None).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn subscription_auth_rejects_api_and_cloud_auth() {
        let directory = tempfile::tempdir().unwrap();
        for status in [
            r#"{"authMethod":"api_key"}"#,
            r#"{"authMethod":"api_key_helper"}"#,
            r#"{"authMethod":"oauth_token"}"#,
            r#"{"authMethod":"none"}"#,
            "not-json",
        ] {
            let executable = fake_claude(directory.path(), status, 0);
            let error = check_subscription_auth(&executable, &[], None)
                .expect_err("non-subscription authentication must be rejected");
            assert!(error.to_string().contains("claude auth login"));
        }

        let executable = fake_claude(directory.path(), r#"{"authMethod":"claude.ai"}"#, 1);
        assert!(
            check_subscription_auth(&executable, &[], None)
                .unwrap_err()
                .to_string()
                .contains("claude auth login")
        );
    }

    async fn page_chat_test_services(
        data_dir: &Path,
    ) -> (
        PageChatManager,
        McpHttpTransport,
        Inventory,
        Arc<SecretStore>,
    ) {
        page_chat_test_services_with_sandbox(data_dir, true).await
    }

    async fn page_chat_test_services_with_sandbox(
        data_dir: &Path,
        with_sandbox: bool,
    ) -> (
        PageChatManager,
        McpHttpTransport,
        Inventory,
        Arc<SecretStore>,
    ) {
        let inventory = Inventory::open(&data_dir.join("inventory.db"))
            .await
            .unwrap();
        let secrets_path = data_dir.join("secrets");
        let secrets = tokio::task::spawn_blocking(move || {
            SecretStore::open(
                &secrets_path,
                &SecretString::from("test-password".to_string()),
            )
        })
        .await
        .unwrap()
        .unwrap();
        let secrets = Arc::new(secrets);
        let jobs = Jobs::new(
            inventory.clone(),
            secrets.clone(),
            data_dir.join("job-logs"),
        );
        let registry = Registry::new(
            inventory.clone(),
            secrets.clone(),
            Arc::new(jobs.detached()),
        );
        jobs.attach_registry(registry.clone());
        let transport = McpHttpTransport::new(registry.clone(), inventory.clone());
        let manager = PageChatManager::new(
            inventory.clone(),
            registry,
            jobs,
            transport.clone(),
            "127.0.0.1:7480".parse().unwrap(),
            data_dir.to_path_buf(),
        );
        #[cfg(target_os = "linux")]
        let manager = if with_sandbox {
            manager.with_sandbox_launcher(install_fake_sandbox(data_dir))
        } else {
            manager
        };
        #[cfg(not(target_os = "linux"))]
        let _ = with_sandbox;
        (manager, transport, inventory, secrets)
    }

    #[cfg(target_os = "linux")]
    fn install_fake_sandbox(data_dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let launcher = data_dir.join("test-sandbox-launcher");
        let log = data_dir.join("sandbox-args");
        std::fs::write(
            &launcher,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$@\" >> '{}'\n\
                 while [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\n\
                 [ \"$#\" -gt 0 ] || exit 97\n\
                 shift\n\
                 exec \"$@\"\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        launcher
    }

    #[tokio::test]
    async fn workspace_loading_a_new_page_does_not_create_a_session() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;

        let conversation = manager.load(ChatPageKey::Marketplace).await.unwrap();

        assert_eq!(conversation.page, ChatPageKey::Marketplace);
        assert!(conversation.messages.is_empty());
        assert!(!conversation.generation_active);
        assert!(
            inventory
                .page_chat()
                .get("marketplace")
                .await
                .unwrap()
                .is_none()
        );
        assert!(!directory.path().join("page-chat").exists());
    }

    #[tokio::test]
    async fn workspace_is_stable_and_isolated_per_page() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, _inventory, _secrets) =
            page_chat_test_services(directory.path()).await;

        let fleet = manager.prepare_session(ChatPageKey::Fleet).await.unwrap();
        let fleet_again = manager.prepare_session(ChatPageKey::Fleet).await.unwrap();
        let inventory = manager
            .prepare_session(ChatPageKey::Inventory)
            .await
            .unwrap();

        assert_eq!(fleet, fleet_again);
        assert_ne!(fleet.claude_session_id, inventory.claude_session_id);
        assert_ne!(fleet.workspace, inventory.workspace);
        assert!(Path::new(&fleet.workspace).starts_with(directory.path().join("page-chat")));
        assert!(Path::new(&fleet.workspace).is_dir());
        assert!(Path::new(&inventory.workspace).is_dir());
    }

    #[tokio::test]
    async fn workspace_rebases_and_resets_session_when_data_directory_moves() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let store = inventory.page_chat();
        store
            .get_or_create("fleet", "saved-session", "/previous/data/page-chat/fleet")
            .await
            .unwrap();
        store.mark_context_initialized("fleet").await.unwrap();

        let rebased = manager.prepare_session(ChatPageKey::Fleet).await.unwrap();

        assert_eq!(
            Path::new(&rebased.workspace),
            directory.path().join("page-chat/fleet")
        );
        assert_ne!(rebased.claude_session_id, "saved-session");
        assert!(!rebased.context_initialized);
        assert_eq!(store.get("fleet").await.unwrap().unwrap(), rebased);
    }

    #[test]
    fn rebuilt_context_keeps_latest_attempt_and_bounds_history() {
        let messages = vec![
            PageChatMessage {
                id: 1,
                page_key: "fleet".into(),
                turn_id: "turn-old".into(),
                role: PageChatRole::User,
                attempt: 0,
                content: "old question".into(),
                state: AssistantMessageState::Complete,
                created_at: 1,
                updated_at: 1,
            },
            PageChatMessage {
                id: 2,
                page_key: "fleet".into(),
                turn_id: "turn-old".into(),
                role: PageChatRole::Assistant,
                attempt: 1,
                content: "stale failed answer".into(),
                state: AssistantMessageState::Failed,
                created_at: 2,
                updated_at: 2,
            },
            PageChatMessage {
                id: 3,
                page_key: "fleet".into(),
                turn_id: "turn-old".into(),
                role: PageChatRole::Assistant,
                attempt: 2,
                content: "latest saved answer".into(),
                state: AssistantMessageState::Complete,
                created_at: 3,
                updated_at: 3,
            },
            PageChatMessage {
                id: 4,
                page_key: "fleet".into(),
                turn_id: "turn-current".into(),
                role: PageChatRole::User,
                attempt: 0,
                content: "current user turn".into(),
                state: AssistantMessageState::Complete,
                created_at: 4,
                updated_at: 4,
            },
        ];

        let prompt = build_context_prompt(&messages, "turn-current", "current question");

        assert!(prompt.contains("old question"));
        assert!(prompt.contains("latest saved answer"));
        assert!(!prompt.contains("stale failed answer"));
        assert!(!prompt.contains("current user turn"));
        assert!(prompt.contains("current question"));

        let oversized = vec![PageChatMessage {
            id: 5,
            page_key: "fleet".into(),
            turn_id: "turn-long".into(),
            role: PageChatRole::User,
            attempt: 0,
            content: "x".repeat(MAX_REBUILT_CONTEXT_CHARS * 2),
            state: AssistantMessageState::Complete,
            created_at: 5,
            updated_at: 5,
        }];
        let bounded = build_context_prompt(&oversized, "current", "next");
        assert!(
            bounded.chars().count() <= MAX_REBUILT_CONTEXT_CHARS + "next".chars().count() + 128
        );
    }

    #[tokio::test]
    async fn loading_a_page_recovers_orphaned_streaming_assistant_rows() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let store = inventory.page_chat();
        store
            .get_or_create("fleet", "fleet-session", "/chat/fleet")
            .await
            .unwrap();
        store
            .record_user("fleet", "turn-one", "List fleet")
            .await
            .unwrap();
        store.begin_assistant("fleet", "turn-one").await.unwrap();

        let conversation = manager.load(ChatPageKey::Fleet).await.unwrap();

        assert!(!conversation.generation_active);
        assert_eq!(
            conversation.messages[1].state,
            AssistantMessageState::Interrupted
        );
    }

    #[tokio::test]
    async fn workspace_page_brief_contains_non_secret_context() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, secrets) =
            page_chat_test_services(directory.path()).await;
        let secret_material = b"page-chat-secret-material";
        let secret_ref = secrets.put(SecretKind::Password, secret_material).unwrap();
        inventory
            .add_vps(NewVps {
                name: "fleet-context-box".into(),
                provider: Some("test".into()),
                ip: "127.0.0.1".parse().unwrap(),
                ssh_port: 22,
                ssh_user: "deploy".into(),
                key_ref: None,
                password_ref: Some(secret_ref),
                external_id: None,
            })
            .await
            .unwrap();

        let brief = manager.page_brief(ChatPageKey::Fleet).await.unwrap();

        assert!(brief.contains("fleet"));
        assert!(brief.contains("fleet-context-box"));
        assert!(!brief.contains(std::str::from_utf8(secret_material).unwrap()));
    }

    #[tokio::test]
    async fn workspace_mcp_config_is_private_unique_and_revoked_when_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, transport, _inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let fleet = manager.prepare_session(ChatPageKey::Fleet).await.unwrap();
        let inventory = manager
            .prepare_session(ChatPageKey::Inventory)
            .await
            .unwrap();

        let fleet_config = manager.create_mcp_config(&fleet).await.unwrap();
        let inventory_config = manager.create_mcp_config(&inventory).await.unwrap();

        assert_ne!(fleet_config.path, inventory_config.path);
        assert_ne!(fleet_config.token, inventory_config.token);
        assert_eq!(
            transport.resolve(&fleet_config.token).as_deref(),
            Some(format!("page-chat:{}", fleet.claude_session_id).as_str())
        );
        assert_eq!(
            transport.resolve(&inventory_config.token).as_deref(),
            Some(format!("page-chat:{}", inventory.claude_session_id).as_str())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&fleet_config.path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        let fleet_path = fleet_config.path.clone();
        let inventory_path = inventory_config.path.clone();
        let fleet_token = fleet_config.token.clone();
        let inventory_token = inventory_config.token.clone();
        drop(fleet_config);
        drop(inventory_config);

        assert!(!fleet_path.exists());
        assert!(!inventory_path.exists());
        assert!(transport.resolve(&fleet_token).is_none());
        assert!(transport.resolve(&inventory_token).is_none());
    }

    #[test]
    fn process_stream_parser_emits_text_deltas_and_ignores_other_events() {
        let text_delta = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hello"}}}"#;
        let tool_event = r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","name":"remotease"}}}"#;

        assert_eq!(stream_event(text_delta), Some("hello".to_string()));
        assert_eq!(stream_event(tool_event), None);
        assert_eq!(stream_event("not json"), None);
    }

    #[cfg(unix)]
    fn install_fake_claude(bin_dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        std::fs::create_dir_all(bin_dir).unwrap();
        let path = bin_dir.join("claude");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    fn fake_claude_body(
        call_log: &Path,
        auth_status: &str,
        auth_exit: i32,
        model_body: &str,
    ) -> String {
        format!(
            "if [ \"$1\" = auth ] && [ \"$2\" = status ]; then\n\
             printf '%s\\n' '{auth_status}'\n\
             exit {auth_exit}\n\
             fi\n\
             printf 'call\\n' >> '{}'\n\
             {model_body}\n",
            call_log.display()
        )
    }

    #[cfg(unix)]
    async fn process_events(
        receiver: &mut tokio::sync::mpsc::Receiver<ChatEvent>,
    ) -> Vec<ChatEvent> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut events = Vec::new();
            while let Some(event) = receiver.recv().await {
                let terminal = matches!(event, ChatEvent::Done | ChatEvent::Error { .. });
                events.push(event);
                if terminal {
                    break;
                }
            }
            events
        })
        .await
        .expect("chat process should finish")
    }

    #[cfg(unix)]
    async fn wait_until_inactive(manager: &PageChatManager, page: ChatPageKey) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !manager.load(page).await.unwrap().generation_active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("chat generation should become inactive");
    }

    #[cfg(unix)]
    async fn mcp_file_and_token(workspace: &str) -> (PathBuf, String) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut entries = tokio::fs::read_dir(workspace).await.unwrap();
                while let Some(entry) = entries.next_entry().await.unwrap() {
                    let path = entry.path();
                    if path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(".remotease-mcp-"))
                    {
                        let config: serde_json::Value =
                            serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
                        let url = config["mcpServers"]["remotease"]["url"].as_str().unwrap();
                        return (path, url.rsplit('/').next().unwrap().to_string());
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("per-invocation MCP config should be written")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_send_streams_output_and_cleans_up_mcp_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, transport, _inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let calls = directory.path().join("calls");
        let bin = directory.path().join("bin");
        install_fake_claude(
            &bin,
            &fake_claude_body(
                &calls,
                r#"{"authMethod":"claude.ai"}"#,
                0,
                r#"printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hello"}}}'
                   exec /bin/sleep 1"#,
            ),
        );
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        let mut receiver = manager
            .send(ChatPageKey::Fleet, "turn-one".into(), "say hello".into())
            .await
            .unwrap();
        let (mcp_path, token) = mcp_file_and_token(
            &manager
                .inventory
                .page_chat()
                .get("fleet")
                .await
                .unwrap()
                .unwrap()
                .workspace,
        )
        .await;
        let session = manager
            .inventory
            .page_chat()
            .get("fleet")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            transport.resolve(&token).as_deref(),
            Some(format!("page-chat:{}", session.claude_session_id).as_str())
        );

        let events = process_events(&mut receiver).await;
        assert_eq!(
            events,
            vec![
                ChatEvent::Delta {
                    text: "hello".into()
                },
                ChatEvent::Done
            ]
        );
        assert!(!mcp_path.exists());
        assert!(transport.resolve(&token).is_none());
        let messages = manager
            .inventory
            .page_chat()
            .messages("fleet")
            .await
            .unwrap();
        assert_eq!(messages[0].role, PageChatRole::User);
        assert_eq!(messages[1].state, AssistantMessageState::Complete);
        assert_eq!(messages[1].content, "hello");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn process_invokes_auth_and_generation_through_landlock_launcher() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, _inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let bin = directory.path().join("bin");
        install_fake_claude(
            &bin,
            &fake_claude_body(
                &directory.path().join("calls"),
                r#"{"authMethod":"claude.ai"}"#,
                0,
                "printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\"}'",
            ),
        );
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        let mut receiver = manager
            .send(ChatPageKey::Fleet, "turn-one".into(), "hello".into())
            .await
            .unwrap();
        assert!(matches!(
            process_events(&mut receiver).await.last(),
            Some(ChatEvent::Done)
        ));

        let args = std::fs::read_to_string(directory.path().join("sandbox-args")).unwrap();
        let workspace = directory.path().join("page-chat/fleet");
        assert_eq!(args.lines().filter(|arg| *arg == "--").count(), 2);
        assert!(args.lines().any(|arg| arg == workspace.to_string_lossy()));
        assert!(
            !args
                .lines()
                .any(|arg| arg == directory.path().to_string_lossy())
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn process_refuses_to_start_without_a_sandbox_launcher() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services_with_sandbox(directory.path(), false).await;
        let bin = directory.path().join("bin");
        let calls = directory.path().join("calls");
        install_fake_claude(
            &bin,
            &fake_claude_body(&calls, r#"{"authMethod":"claude.ai"}"#, 0, "exit 0"),
        );
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        let error = manager
            .send(ChatPageKey::Fleet, "turn-one".into(), "hello".into())
            .await
            .unwrap_err();

        assert!(matches!(error, ChatError::SandboxUnavailable));
        assert!(inventory.page_chat().get("fleet").await.unwrap().is_none());
        assert!(!directory.path().join("page-chat").exists());
        assert!(!calls.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_subsequent_send_resumes_the_established_session() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let call_log = directory.path().join("invocations");
        let bin = directory.path().join("bin");
        let model_body = format!(
            "printf '%s %s\\n' \"$7\" \"$8\" >> '{}'\n\
             printf '%s\\n' '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_delta\",\"delta\":{{\"type\":\"text_delta\",\"text\":\"ok\"}}}}}}'",
            call_log.display()
        );
        install_fake_claude(
            &bin,
            &fake_claude_body(
                &directory.path().join("calls"),
                r#"{"authMethod":"claude.ai"}"#,
                0,
                &model_body,
            ),
        );
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        for (turn_id, prompt) in [("turn-one", "first"), ("turn-two", "second")] {
            let mut receiver = manager
                .send(ChatPageKey::Fleet, turn_id.into(), prompt.into())
                .await
                .unwrap();
            assert!(matches!(
                process_events(&mut receiver).await.last(),
                Some(ChatEvent::Done)
            ));
        }

        let invocations = std::fs::read_to_string(call_log).unwrap();
        let mut lines = invocations.lines();
        let (first_flag, first_id) = lines.next().unwrap().split_once(' ').unwrap();
        let (second_flag, second_id) = lines.next().unwrap().split_once(' ').unwrap();
        assert_eq!(first_flag, "--session-id");
        assert_eq!(second_flag, "--resume");
        assert_eq!(first_id, second_id);
        assert!(
            inventory
                .page_chat()
                .get("fleet")
                .await
                .unwrap()
                .unwrap()
                .context_initialized
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_subscription_failure_does_not_create_a_session_or_user_turn() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let bin = directory.path().join("bin");
        install_fake_claude(
            &bin,
            &fake_claude_body(
                &directory.path().join("calls"),
                r#"{"authMethod":"api_key"}"#,
                0,
                "exit 0",
            ),
        );
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        let error = manager
            .send(ChatPageKey::Fleet, "turn-one".into(), "hello".into())
            .await
            .unwrap_err();

        assert!(error.to_string().contains("claude auth login"));
        assert!(inventory.page_chat().get("fleet").await.unwrap().is_none());
        assert!(
            inventory
                .page_chat()
                .messages("fleet")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!directory.path().join("page-chat").exists());
    }

    #[tokio::test]
    async fn process_invalid_user_message_is_rejected_before_workspace_creation() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let empty_path = tempfile::tempdir().unwrap();
        let manager = manager.with_cli_search_path(empty_path.path().as_os_str().to_owned());

        let empty = manager
            .send(ChatPageKey::Fleet, "turn-empty".into(), " \n\t ".into())
            .await
            .unwrap_err();
        let oversized = manager
            .send(
                ChatPageKey::Fleet,
                "turn-large".into(),
                "x".repeat(PAGE_CHAT_MESSAGE_MAX_CHARS + 1),
            )
            .await
            .unwrap_err();

        assert!(matches!(empty, ChatError::InvalidMessage));
        assert!(matches!(oversized, ChatError::InvalidMessage));
        assert!(inventory.page_chat().get("fleet").await.unwrap().is_none());
        assert!(!directory.path().join("page-chat").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_missing_claude_cli_does_not_create_a_session_or_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let empty_path = tempfile::tempdir().unwrap();
        let manager = manager.with_cli_search_path(empty_path.path().as_os_str().to_owned());

        assert!(matches!(
            manager
                .send(ChatPageKey::Fleet, "turn-one".into(), "hello".into())
                .await,
            Err(ChatError::CliNotInstalled)
        ));
        assert!(inventory.page_chat().get("fleet").await.unwrap().is_none());
        assert!(!directory.path().join("page-chat").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_spawn_failure_marks_attempt_failed_and_removes_mcp_config() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let bin = directory.path().join("bin");
        #[cfg_attr(target_os = "linux", allow(unused_variables))]
        let executable = install_fake_claude(&bin, "");
        // On Linux the child is the sandbox launcher, so the spawn only fails
        // if *that* is unrunnable; removing the CLI would just make the
        // launcher's inner `exec` fail after a successful spawn.
        #[cfg(target_os = "linux")]
        let disable = format!(
            "/bin/chmod 644 '{}'",
            directory.path().join("test-sandbox-launcher").display()
        );
        #[cfg(not(target_os = "linux"))]
        let disable = format!("/bin/rm '{}'", executable.display());
        let body = format!(
            "if [ \"$1\" = auth ] && [ \"$2\" = status ]; then\n\
             printf '%s\\n' '{{\"authMethod\":\"claude.ai\"}}'\n\
             {disable}\n\
             exit 0\n\
             fi\n\
             exit 0\n"
        );
        install_fake_claude(&bin, &body);
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        let error = manager
            .send(ChatPageKey::Fleet, "turn-one".into(), "hello".into())
            .await
            .unwrap_err();

        assert!(matches!(error, ChatError::ProcessStart(_)));
        let session = inventory.page_chat().get("fleet").await.unwrap().unwrap();
        let messages = inventory.page_chat().messages("fleet").await.unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].state, AssistantMessageState::Failed);
        let mut entries = tokio::fs::read_dir(&session.workspace).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(
                !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".remotease-mcp-"),
                "temporary MCP config remained after spawn failure"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_duplicate_send_is_rejected_and_retry_keeps_one_user_message() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let calls = directory.path().join("calls");
        let session_calls = directory.path().join("session-calls");
        let bin = directory.path().join("bin");
        let model_body = format!(
            "printf '%s %s\\n' \"$7\" \"$8\" >> '{}'\n\
             printf '%s\\n' '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_delta\",\"delta\":{{\"type\":\"text_delta\",\"text\":\"partial\"}}}}}}'\n\
             exit 1",
            session_calls.display()
        );
        install_fake_claude(
            &bin,
            &fake_claude_body(&calls, r#"{"authMethod":"claude.ai"}"#, 0, &model_body),
        );
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        let mut first = manager
            .send(ChatPageKey::Fleet, "turn-one".into(), "hello".into())
            .await
            .unwrap();
        assert!(matches!(
            process_events(&mut first).await.last(),
            Some(ChatEvent::Error { .. })
        ));
        assert!(
            manager
                .send(ChatPageKey::Fleet, "turn-one".into(), "hello".into())
                .await
                .is_err()
        );
        let mut retry = manager
            .retry(ChatPageKey::Fleet, "turn-one".into())
            .await
            .unwrap();
        assert!(matches!(
            process_events(&mut retry).await.last(),
            Some(ChatEvent::Error { .. })
        ));

        assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 2);
        let messages = inventory.page_chat().messages("fleet").await.unwrap();
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.role == PageChatRole::User)
                .count(),
            1
        );
        let attempts = messages
            .iter()
            .filter(|message| message.role == PageChatRole::Assistant)
            .collect::<Vec<_>>();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].attempt, 1);
        assert_eq!(attempts[1].attempt, 2);
        assert!(attempts.iter().all(|message| {
            message.state == AssistantMessageState::Failed && message.content == "partial"
        }));
        let invocations = std::fs::read_to_string(session_calls).unwrap();
        let mut lines = invocations.lines();
        let (first_flag, first_id) = lines.next().unwrap().split_once(' ').unwrap();
        let (retry_flag, retry_id) = lines.next().unwrap().split_once(' ').unwrap();
        assert_eq!(first_flag, "--session-id");
        assert_eq!(retry_flag, "--session-id");
        assert_ne!(first_id, retry_id);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_stop_and_receiver_disconnect_interrupt_partial_output() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let calls = directory.path().join("calls");
        let bin = directory.path().join("bin");
        install_fake_claude(
            &bin,
            &fake_claude_body(
                &calls,
                r#"{"authMethod":"claude.ai"}"#,
                0,
                r#"printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"partial"}}}'
                   exec /bin/sleep 30"#,
            ),
        );
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        let mut stopped = manager
            .send(ChatPageKey::Fleet, "stop-turn".into(), "stop me".into())
            .await
            .unwrap();
        assert!(matches!(
            stopped.recv().await,
            Some(ChatEvent::Delta { .. })
        ));
        let while_active = manager.load(ChatPageKey::Fleet).await.unwrap();
        assert!(while_active.generation_active);
        assert_eq!(
            while_active.messages.last().unwrap().state,
            AssistantMessageState::Streaming
        );
        let (stopped_config, stopped_token) = mcp_file_and_token(
            &manager
                .inventory
                .page_chat()
                .get("fleet")
                .await
                .unwrap()
                .unwrap()
                .workspace,
        )
        .await;
        assert!(manager.stop(ChatPageKey::Fleet).await.unwrap());
        wait_until_inactive(&manager, ChatPageKey::Fleet).await;
        assert!(!stopped_config.exists());
        assert!(transport.resolve(&stopped_token).is_none());
        let stopped_messages = inventory.page_chat().messages("fleet").await.unwrap();
        assert_eq!(
            stopped_messages.last().unwrap().state,
            AssistantMessageState::Interrupted
        );

        assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_receiver_disconnect_lets_the_answer_finish() {
        // Leaving the page drops the stream, not the answer: the generation
        // keeps persisting deltas and completes, and `load` returns it.
        let directory = tempfile::tempdir().unwrap();
        let (manager, transport, inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let calls = directory.path().join("calls");
        let bin = directory.path().join("bin");
        install_fake_claude(
            &bin,
            &fake_claude_body(
                &calls,
                r#"{"authMethod":"claude.ai"}"#,
                0,
                r#"printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"one "}}}'
                   /bin/sleep 1
                   printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"two"}}}'"#,
            ),
        );
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        let mut stream = manager
            .send(
                ChatPageKey::Inventory,
                "detach-turn".into(),
                "answer slowly".into(),
            )
            .await
            .unwrap();
        assert!(matches!(stream.recv().await, Some(ChatEvent::Delta { .. })));
        let (config, token) = mcp_file_and_token(
            &manager
                .inventory
                .page_chat()
                .get("inventory")
                .await
                .unwrap()
                .unwrap()
                .workspace,
        )
        .await;
        drop(stream);
        let during = manager.load(ChatPageKey::Inventory).await.unwrap();
        assert!(
            during.generation_active,
            "the answer is still being written"
        );
        wait_until_inactive(&manager, ChatPageKey::Inventory).await;
        assert!(!config.exists());
        assert!(transport.resolve(&token).is_none());
        let messages = inventory.page_chat().messages("inventory").await.unwrap();
        let last = messages.last().unwrap();
        assert_eq!(last.state, AssistantMessageState::Complete);
        assert_eq!(last.content, "one two");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_allows_only_one_child_per_page() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, _transport, _inventory, _secrets) =
            page_chat_test_services(directory.path()).await;
        let calls = directory.path().join("calls");
        let bin = directory.path().join("bin");
        install_fake_claude(
            &bin,
            &fake_claude_body(
                &calls,
                r#"{"authMethod":"claude.ai"}"#,
                0,
                r#"printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"running"}}}'
                   exec /bin/sleep 30"#,
            ),
        );
        let manager = manager.with_cli_search_path(bin.as_os_str().to_owned());

        let mut first = manager
            .send(ChatPageKey::Fleet, "turn-one".into(), "first".into())
            .await
            .unwrap();
        assert!(matches!(first.recv().await, Some(ChatEvent::Delta { .. })));
        assert!(
            manager
                .send(ChatPageKey::Fleet, "turn-two".into(), "second".into())
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 1);
        assert!(manager.stop(ChatPageKey::Fleet).await.unwrap());
        wait_until_inactive(&manager, ChatPageKey::Fleet).await;
    }
}

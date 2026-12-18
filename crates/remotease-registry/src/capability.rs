use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_secrets::SecretStore;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::Registry;

/// HTTP header carrying the agent session id on the platform's
/// agent-facing routes (`/api/agent/*`). A bridged `remotease mcp`
/// subprocess stamps it so serve-side audit attributes each call to
/// `agent:<id>` — the same actor an in-process MCP invoke would get.
pub const AGENT_SESSION_HEADER: &str = "x-remotease-agent-session";

/// The only identity in the platform: a human driving the UI, or an agent
/// session (its MCP session id) calling capabilities as tools. Everything
/// auditable is attributable to exactly one of these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    Human,
    Agent(String),
}

impl Actor {
    pub fn is_agent(&self) -> bool {
        matches!(self, Actor::Agent(_))
    }

    /// Parse the audit/jobs-table representation (`human` | `agent:<id>`).
    pub fn parse(s: &str) -> Option<Actor> {
        if s == "human" {
            Some(Actor::Human)
        } else {
            s.strip_prefix("agent:")
                .map(|id| Actor::Agent(id.to_string()))
        }
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Actor::Human => f.write_str("human"),
            Actor::Agent(id) => write!(f, "agent:{id}"),
        }
    }
}

impl Serialize for Actor {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Actor {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Actor, D::Error> {
        let s = String::deserialize(d)?;
        Actor::parse(&s).ok_or_else(|| serde::de::Error::custom(format!("bad actor: {s:?}")))
    }
}

/// Behavior gates on a capability, checked by the registry on every invoke.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct CapabilityFlags {
    /// Runs only inside a job with an approval checkpoint.
    pub destructive: bool,
    /// Rejects `Actor::Agent` callers (e.g. final destructive confirmations).
    pub human_only: bool,
    /// Expected to run long; callers should treat it as a job, not a request.
    pub long_running: bool,
}

/// JSON Schemas (as `serde_json::Value`) for a capability's input and output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilitySchema {
    pub input: Value,
    pub output: Value,
}

/// Public description of a registered capability, returned by
/// [`Registry::list`]. Enough for the web API and MCP tool registration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityMeta {
    pub name: String,
    pub flags: CapabilityFlags,
    pub schema: CapabilitySchema,
}

/// Errors surfaced to capability callers. `code` is the stable string stored
/// in audit `outcome` and returned over the API — never carries input data.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CapabilityError {
    #[error("unknown capability: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The per-(actor, capability) token bucket is empty. Carries the
    /// caller-visible backoff hint; the web layer renders it as HTTP
    /// 429 with `retry_after_ms` in the body.
    #[error("rate limited — retry after {retry_after_ms}ms")]
    RateLimited { retry_after_ms: u64 },
    /// An upstream the capability depends on could not be reached or
    /// answered (a fetched index/artifact, a network peer) — the web
    /// layer renders it as HTTP 503.
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl CapabilityError {
    pub fn code(&self) -> &'static str {
        match self {
            CapabilityError::NotFound(_) => "not_found",
            CapabilityError::PermissionDenied(_) => "permission_denied",
            CapabilityError::InvalidInput(_) => "invalid_input",
            CapabilityError::RateLimited { .. } => "rate_limited",
            CapabilityError::Unavailable(_) => "unavailable",
            CapabilityError::Internal(_) => "internal",
        }
    }
}

/// Services handed to a capability on each call. Capabilities consume
/// platform services only through this context — never by reaching into
/// service internals. `secrets` is an opaque handle: resolving material is
/// impossible without the secrets crate's `resolver` feature, which this
/// crate does not enable.
pub struct CallCtx {
    pub actor: Actor,
    pub registry: Registry,
    pub inventory: Inventory,
    pub secrets: Arc<SecretStore>,
    pub jobs: Arc<dyn JobsHandle>,
    /// The durable job this call is running inside, when the capability is
    /// being executed as a job handler — or was invoked *by* one through
    /// [`Registry::invoke_nested`]/[`crate::Registry::invoke_scoped`]. `None`
    /// for top-level invokes (UI, MCP, web, a plugin `cap_call` made outside
    /// a job). Used by host-fn bridges (e.g. the plugin host) to route
    /// `job_checkpoint`/`job_log` to the real run, and by job-scoped caps
    /// (e.g. `provider.create`) to refuse out-of-job callers.
    pub in_job: Option<Arc<dyn JobRun>>,
}

/// A unit of work the platform executes on behalf of a caller.
#[async_trait]
pub trait Capability: Send + Sync {
    fn name(&self) -> &str;
    fn schema(&self) -> CapabilitySchema;
    fn flags(&self) -> CapabilityFlags;
    /// The plugin providing this capability, when it is a plugin adapter —
    /// `None` for native capabilities. Lets the registry remove exactly one
    /// plugin's registrations on `plugin.revoke`.
    fn plugin_id(&self) -> Option<&str> {
        None
    }
    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError>;
}

/// Metadata recorded durably for a submitted job (spec §6 `jobs` row).
#[derive(Debug, Clone)]
pub struct JobMeta {
    pub capability: String,
    /// SHA-256 hex of the canonical JSON input — raw inputs are never stored.
    pub input_hash: String,
    pub actor: Actor,
    pub requires_approval: bool,
}

/// The outcome of one recipe step, reported via [`JobRun::step`]. Decided
/// by the shared recipe executor from the step's own `check`/`run`/
/// `verify` results — never inferred from log text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    /// The step's `run` is executing (or about to).
    Running,
    /// The step's `check` probe already reported success — `run` was
    /// never executed.
    Skipped,
    Done,
    Failed,
}

/// Runtime surface a job handler sees. `remotease-jobs` supplies the
/// concrete context; capabilities depend only on this trait.
#[async_trait]
pub trait JobRun: Send + Sync {
    /// Record a named checkpoint durably. When the job was submitted
    /// `requires_approval` and the handler lists `step` in
    /// [`JobHandler::destructive_steps`], this pauses the job at
    /// `AwaitingApproval` until approval; otherwise it returns immediately
    /// after recording progress.
    async fn checkpoint(&self, step: &str) -> Result<(), CapabilityError>;
    /// Append a line to the job's streamed log.
    async fn log(&self, line: &str) -> Result<(), CapabilityError>;

    /// Record one recipe step's structured status — durable and streamed,
    /// independent of `checkpoint`'s approval-gate role. Every call for a
    /// given `name` overwrites that step's prior status (e.g. `Running`
    /// then `Done`).
    async fn step(&self, name: &str, status: StepStatus) -> Result<(), CapabilityError>;

    /// True once this job has passed at least one *gated* approval
    /// checkpoint — a human approved one of its destructive steps.
    /// Destructive lifecycle caps (`provider.create`/`provider.delete`)
    /// require this: `in_job` alone proves the caller is a job, not that
    /// a human ever approved anything.
    fn gate_passed(&self) -> bool {
        false
    }
}

/// Durable work executed by the job runner on behalf of a capability.
/// Defined here so [`JobsHandle`] can name the handler type without
/// depending on `remotease-jobs`.
#[async_trait]
pub trait JobHandler: Send + Sync {
    /// One plain-language line saying what this job does and to which box
    /// ("Harden box web-1"). Stored with the job so the Jobs list and the
    /// approval banner can say more than a capability name. `None` falls
    /// back to the capability name.
    fn summary(&self) -> Option<String> {
        None
    }

    /// Steps an approval gate pauses on. `job.checkpoint(step)` on one of
    /// these parks a `requires_approval` job at `AwaitingApproval`; a
    /// checkpoint on any other step only records progress. Owned names: a
    /// handler's gated steps may be runtime data (e.g. recipe steps with
    /// `destructive: true`), not only 'static strs.
    fn destructive_steps(&self) -> Vec<String> {
        Vec::new()
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError>;
}

/// Handle to the durable job runner carried in [`CallCtx`]. Defined in this
/// crate (the trait is the boundary); `remotease-jobs` implements it.
#[async_trait]
pub trait JobsHandle: Send + Sync {
    /// Submit a durable job running `handler`. Returns the job id.
    async fn submit(
        &self,
        handler: Arc<dyn JobHandler>,
        meta: JobMeta,
    ) -> Result<i64, CapabilityError>;
    /// Approve a job paused at an approval checkpoint.
    async fn approve(&self, job_id: i64) -> Result<(), CapabilityError>;
    /// Count in-flight jobs (`queued`/`running`/`awaiting`) whose
    /// `capability` is in `capabilities` — used to bound how many durable
    /// jobs a plugin may keep open at once.
    async fn active_jobs(&self, capabilities: &[String]) -> Result<usize, CapabilityError>;
}

/// Placeholder runner used before `remotease-jobs` is wired in — and for
/// tests that do not exercise jobs. Every operation fails closed.
pub struct NoopJobs;

#[async_trait]
impl JobsHandle for NoopJobs {
    async fn submit(
        &self,
        _handler: Arc<dyn JobHandler>,
        _meta: JobMeta,
    ) -> Result<i64, CapabilityError> {
        Err(CapabilityError::Internal(
            "job runner unavailable".to_string(),
        ))
    }

    async fn approve(&self, _job_id: i64) -> Result<(), CapabilityError> {
        Err(CapabilityError::Internal(
            "job runner unavailable".to_string(),
        ))
    }

    async fn active_jobs(&self, _capabilities: &[String]) -> Result<usize, CapabilityError> {
        Err(CapabilityError::Internal(
            "job runner unavailable".to_string(),
        ))
    }
}

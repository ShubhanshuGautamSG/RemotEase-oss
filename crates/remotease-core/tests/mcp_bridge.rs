//! Agent parity (spec §7.1): a capability invoked through the bridged
//! `remotease mcp` path executes inside `serve`'s own registry and job
//! runner — never in a private runner inside the MCP subprocess. The
//! test reproduces the review blocker end to end: an agent-submitted
//! approval-gated job parks in the runner `POST /api/jobs/{id}/approve`
//! and `/ws/jobs/{id}` actually reach.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_mcp::{McpServer, PlatformClient};
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler,
    JobMeta, JobRun, Registry,
};
use remotease_secrets::{SecretStore, SecretString};
use remotease_web::AppState;
use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService};
use rmcp::{RoleServer, ServiceExt};
use serde_json::{Value, json};

const TOKEN: &str = "bridge-test-token";
const AGENT_CAP: &str = "test.gated";
const HUMAN_ONLY_CAP: &str = "admin.only";

/// Submits an approval-gated job — the same shape `vps.harden` produces.
struct GatedCapability;

#[async_trait]
impl Capability for GatedCapability {
    fn name(&self) -> &'static str {
        AGENT_CAP
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!({
                "type": "object",
                "properties": { "job_id": { "type": "integer" } },
                "required": ["job_id"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: true,
            human_only: false,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let job_id = ctx
            .jobs
            .submit(
                Arc::new(GatedJob),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: remotease_registry::input_hash(&input),
                    actor: ctx.actor.clone(),
                    requires_approval: true,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// Parks at the gated `lockout` checkpoint until the human approves.
struct GatedJob;

#[async_trait]
impl JobHandler for GatedJob {
    fn destructive_steps(&self) -> Vec<String> {
        vec!["lockout".to_string()]
    }

    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.log("before gate").await?;
        job.checkpoint("lockout").await?;
        job.log("after gate").await?;
        Ok(json!({"done": true}))
    }
}

/// Never offered to agents — mirrors the `human_only` hiding the MCP
/// tool list already enforces.
struct AdminOnly;

#[async_trait]
impl Capability for AdminOnly {
    fn name(&self) -> &'static str {
        HUMAN_ONLY_CAP
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!(true),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            human_only: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({"ok": true}))
    }
}

/// Stand up the platform pieces `serve` builds, bound to an ephemeral
/// port. Returns the bind addr plus the runner the HTTP routes drive —
/// the same runner an agent-submitted job must land in.
async fn platform(dir: &Path) -> (SocketAddr, Jobs) {
    let inventory = Inventory::open(&dir.join("remotease.db")).await.unwrap();
    let secrets_dir = dir.join("secrets");
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&secrets_dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    let secrets = Arc::new(secrets);
    let jobs = Jobs::new(inventory.clone(), secrets.clone(), dir.join("job-logs"));
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    registry.register(Arc::new(GatedCapability));
    registry.register(Arc::new(AdminOnly));

    let state = AppState::new(registry, jobs.clone(), TOKEN.to_string());
    let app = remotease_web::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, jobs)
}

/// A bridged MCP server (server half on a memory duplex) plus the rmcp
/// client talking to it — the wire shape `remotease mcp` serves an agent
/// CLI when a `serve` answers its probe.
async fn connect(
    bind: SocketAddr,
) -> (
    RunningService<RoleClient, ()>,
    tokio::task::JoinHandle<()>,
    String,
) {
    let mut platform = PlatformClient::new(bind, TOKEN.to_string());
    assert!(
        platform.probe().await,
        "PlatformClient::probe must find and register with the running serve"
    );
    let session_id = platform.session_id().to_string();

    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let server = McpServer::bridged(platform);
    let server_task = tokio::spawn(async move {
        let service = <McpServer as ServiceExt<RoleServer>>::serve(server, server_transport)
            .await
            .unwrap();
        service.waiting().await.unwrap();
    });
    let client = ().serve(client_transport).await.unwrap();
    (client, server_task, session_id)
}

async fn wait_for(jobs: &Jobs, id: JobId, pred: impl Fn(&JobState) -> bool) -> JobState {
    for _ in 0..300 {
        let rec = jobs.get(id).await.unwrap();
        if pred(&rec.state) {
            return rec.state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job {} did not reach expected state", id.0);
}

#[tokio::test]
async fn agent_invoked_gated_job_passes_serve_approval_gate() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, jobs) = platform(dir.path()).await;
    let (client, server_task, session_id) = connect(addr).await;

    // tools/list mirrors the agent-visible registry the bridge sees.
    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(names.contains(&AGENT_CAP), "tools: {names:?}");
    assert!(
        !names.contains(&HUMAN_ONLY_CAP),
        "human_only capability leaked into agent tool list: {names:?}"
    );

    // The agent submits the approval-gated job. Before the bridge this
    // ran in the MCP subprocess's own runner — the approval endpoint and
    // job WS in `serve` could never reach it.
    let result = client
        .call_tool(CallToolRequestParams::new(AGENT_CAP).with_arguments(serde_json::Map::new()))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false), "result: {result:?}");
    let job_id = JobId(
        result.structured_content.expect("job result")["job_id"]
            .as_i64()
            .expect("job_id"),
    );

    // The job landed in serve's runner, attributed to the agent session.
    let state = wait_for(&jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "lockout".to_string()
        }
    );
    let rec = jobs.get(job_id).await.unwrap();
    assert_eq!(rec.actor, Actor::Agent(session_id));

    // The UI's live stream sees this job — snapshot, then real events.
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/jobs/{}?token={TOKEN}", job_id.0))
            .await
            .unwrap();

    // The human's approve reaches the live task — the review blocker:
    // previously this found no local task, marked the row `interrupted`,
    // and returned 409.
    let res = reqwest::Client::new()
        .post(format!("http://{addr}/api/jobs/{}/approve", job_id.0))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200, "approve: {:?}", res.status());

    // Job completes and the WS stream reports it (finding: agent jobs
    // rendered a snapshot then went silent).
    use futures_util::StreamExt;
    let mut saw_done_on_ws = false;
    for _ in 0..30 {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for job events")
            .expect("ws stream ended")
            .unwrap();
        let event: Value = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
        if event["kind"] == "state" && event["state"]["state"] == "done" {
            saw_done_on_ws = true;
            break;
        }
    }
    assert!(
        saw_done_on_ws,
        "ws stream never delivered the agent job's terminal state"
    );
    let state = wait_for(&jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    client.cancel().await.unwrap();
    server_task.await.unwrap();
}

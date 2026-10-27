//! M5 Task 6 acceptance (remove): `clis.remove` — the destructive,
//! approval-gated fleet job. `ssh.exec`/`ssh.probe` are scripted fakes
//! (no SSH, no remote `rm` ever runs); `inventory.vps.get` and
//! `inventory.clis.*` are the real platform caps over a temp-db
//! `Inventory`.
//!
//! Covered: the job parks at the `remove` checkpoint before any remote
//! call; past the gate the generated teardown runs, the tool is
//! re-probed and dropped from the persisted row; a tool still present
//! afterwards stays recorded and the job log says so; script failure
//! leaves the row untouched; unknown vps is rejected before submit.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, Registry,
};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

/// Scripted `ssh.exec`: records every command the job sends and replies
/// from a per-test queue, in call order. An unscripted call errors, so a
/// pre-gate exec is caught, never silently served.
struct FakeExec {
    calls: Mutex<Vec<String>>,
    inputs: Mutex<Vec<Value>>,
    replies: Mutex<VecDeque<Value>>,
}

impl FakeExec {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn inputs(&self) -> Vec<Value> {
        self.inputs.lock().unwrap().clone()
    }
}

#[async_trait]
impl Capability for FakeExec {
    fn name(&self) -> &'static str {
        "ssh.exec"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!({"type": "object"}),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let cmd = input["cmd"].as_str().unwrap_or_default().to_string();
        self.calls.lock().unwrap().push(cmd.clone());
        self.inputs.lock().unwrap().push(input.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| CapabilityError::Internal(format!("unscripted ssh.exec: {cmd}")))
    }
}

/// Scripted `ssh.probe`: always reachable.
struct FakeProbe;

#[async_trait]
impl Capability for FakeProbe {
    fn name(&self) -> &'static str {
        "ssh.probe"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!({"type": "object"}),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({ "reachable": true }))
    }
}

struct Harness {
    dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    exec: Arc<FakeExec>,
    vps_id: i64,
}

impl Harness {
    /// The job's durable log file — `<job-id>.log` under job-logs/.
    fn job_log(&self, id: JobId) -> String {
        std::fs::read_to_string(
            self.dir
                .path()
                .join("job-logs")
                .join(format!("{}.log", id.0)),
        )
        .unwrap_or_default()
    }
}

async fn harness(exec_replies: Vec<Value>) -> Harness {
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = Arc::new(
        SecretStore::open(
            &dir.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        dir.path().join("job-logs"),
    );
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());

    let vps_id = inventory
        .add_vps(NewVps {
            name: "fleet-box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            ssh_port: 22,
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: None,
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let exec = Arc::new(FakeExec {
        calls: Mutex::new(Vec::new()),
        inputs: Mutex::new(Vec::new()),
        replies: Mutex::new(exec_replies.into()),
    });
    registry.register(exec.clone());
    registry.register(Arc::new(FakeProbe));
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisGetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisSetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisMergeToolCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisRemoveCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisListCapability));
    remotease_app_clis::register(&registry);

    Harness {
        dir,
        jobs,
        registry,
        exec,
        vps_id,
    }
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

/// Seed a `clis` row through the real cap — the state `clis.remove`
/// exists to tear down.
async fn seed_row(h: &Harness) {
    invoke(
        h,
        "inventory.clis.set",
        json!({
            "record": {
                "vps_id": h.vps_id,
                "tools": [
                    { "name": "claude-code", "version": "2.1.5" },
                    { "name": "codex", "version": "0.4.0" },
                ],
                "probed_at": "1700000000",
            }
        }),
    )
    .await
    .unwrap();
}

async fn stored_tools(h: &Harness, vps_id: i64) -> Vec<Value> {
    let out = invoke(h, "inventory.clis.get", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    out["record"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

async fn invoke_remove(h: &Harness, input: Value) -> JobId {
    let out = invoke(h, "clis.remove", input).await.unwrap();
    JobId(out["job_id"].as_i64().expect("job_id in output"))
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

/// `{exit_code, stdout, stderr}` shaped like a real `ssh.exec` reply.
fn exec_ok(stdout: &str) -> Value {
    json!({ "exit_code": 0, "stdout": stdout, "stderr": "" })
}

fn exec_fail(code: i64, stderr: &str) -> Value {
    json!({ "exit_code": code, "stdout": "", "stderr": stderr })
}

/// Decode the base64 payload out of the transported `echo '<b64>' |`
/// script command — the test's view of what the remote `bash` receives.
fn decode_script(cmd: &str) -> String {
    use base64::Engine;
    let payload = cmd
        .strip_prefix("echo '")
        .and_then(|s| s.strip_suffix("' | base64 -d | bash -s"))
        .unwrap_or_else(|| panic!("command is not the base64 transport: {cmd}"));
    String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .expect("valid base64"),
    )
    .expect("script is utf-8")
}

#[tokio::test]
async fn parks_at_remove_gate_before_any_remote_call() {
    // The teardown reply sits scripted but must not be consumed until a
    // human approves: a consumed reply means an exec ran pre-gate.
    let h = harness(vec![
        exec_ok("remotease-clis: remove complete\n"),
        exec_ok("claude-code\t\n"),
    ])
    .await;
    seed_row(&h).await;

    let job_id = invoke_remove(&h, json!({ "vps_id": h.vps_id, "tool": "claude-code" })).await;
    let state = wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "remove".to_string()
        }
    );

    // The gate is honest: nothing has run remotely and the row still
    // lists both tools.
    assert!(
        h.exec.calls().is_empty(),
        "no ssh.exec may run before approval: {:?}",
        h.exec.calls()
    );
    assert_eq!(stored_tools(&h, h.vps_id).await.len(), 2);

    h.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // Exactly two execs: the teardown script, then the re-probe.
    let calls = h.exec.calls();
    assert_eq!(calls.len(), 2, "exec calls: {calls:?}");
    let script = decode_script(&calls[0]);
    assert!(
        script.contains("npm uninstall -g") && script.contains("@anthropic-ai/claude-code"),
        "the teardown removes the tool: {script}"
    );
    let probe = decode_script(&calls[1]);
    assert!(probe.contains("command -v claude"));

    // The tool is gone from the row; the sibling stays.
    let tools = stored_tools(&h, h.vps_id).await;
    assert_eq!(tools.len(), 1, "stored row: {tools:?}");
    assert_eq!(tools[0]["name"], json!("codex"));

    let result = h.jobs.result(job_id).await.unwrap().expect("job result");
    assert_eq!(result["tool"], json!("claude-code"));
    assert_eq!(result["installed"], json!(false));
}

#[tokio::test]
async fn remove_with_user_threads_it_to_every_ssh_exec_call() {
    let h = harness(vec![
        exec_ok("remotease-clis: remove complete\n"),
        exec_ok("claude-code\t\n"),
    ])
    .await;
    seed_row(&h).await;

    let job_id = invoke_remove(
        &h,
        json!({ "vps_id": h.vps_id, "tool": "claude-code", "user": "alice" }),
    )
    .await;
    wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(job_id).await.unwrap();
    wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Done)).await;

    let inputs = h.exec.inputs();
    assert_eq!(inputs.len(), 2);
    for input in inputs {
        assert_eq!(input["user"], json!("alice"));
    }
}

#[tokio::test]
async fn tool_still_present_after_remove_stays_recorded() {
    // A binary outside the managed prefix survives the teardown — the
    // row must keep describing reality and the log must say so.
    let h = harness(vec![
        exec_ok("remotease-clis: remove complete\n"),
        exec_ok("claude-code\t2.1.5\n"),
    ])
    .await;
    seed_row(&h).await;

    let job_id = invoke_remove(&h, json!({ "vps_id": h.vps_id, "tool": "claude-code" })).await;
    wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let tools = stored_tools(&h, h.vps_id).await;
    assert_eq!(tools.len(), 2, "still installed — the row stays honest");
    let log = h.job_log(job_id);
    assert!(
        log.contains("still present") || log.contains("still installed"),
        "the surviving binary must land in the job log: {log:?}"
    );
}

#[tokio::test]
async fn script_failure_after_approval_leaves_the_row() {
    let h = harness(vec![exec_fail(1, "npm error EACCES")]).await;
    seed_row(&h).await;

    let job_id = invoke_remove(&h, json!({ "vps_id": h.vps_id, "tool": "codex" })).await;
    wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(job_id).await.unwrap();

    let state = wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(error.contains("remove"), "got: {error}");

    // The teardown failed — the row still describes remote reality.
    assert_eq!(h.exec.calls().len(), 1, "exec calls: {:?}", h.exec.calls());
    assert_eq!(stored_tools(&h, h.vps_id).await.len(), 2);
}

#[tokio::test]
async fn absent_tool_still_runs_the_teardown() {
    // A tool not in the row may still carry leftovers — the guarded,
    // idempotent script is safe to run on any box.
    let h = harness(vec![
        exec_ok("remotease-clis: remove complete\n"),
        exec_ok("aider\t\n"),
    ])
    .await;
    let job_id = invoke_remove(&h, json!({ "vps_id": h.vps_id, "tool": "aider" })).await;
    wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let script = decode_script(&h.exec.calls()[0]);
    assert!(script.contains("aider"), "the teardown targets the tool");

    let result = h.jobs.result(job_id).await.unwrap().expect("job result");
    assert_eq!(result["installed"], json!(false));
}

#[tokio::test]
async fn unknown_vps_is_rejected_before_submit() {
    // Same fail-fast as clis.install: a doomed approval gate wastes a
    // human's click.
    let h = harness(Vec::new()).await;
    let err = invoke(
        &h,
        "clis.remove",
        json!({ "vps_id": 4242, "tool": "codex" }),
    )
    .await
    .expect_err("unknown vps must fail");
    assert_eq!(err.code(), "not_found", "got: {err}");
    assert!(
        h.jobs.list().await.unwrap().is_empty(),
        "a rejected invoke must not leave a job row"
    );
    assert!(h.exec.calls().is_empty());
}

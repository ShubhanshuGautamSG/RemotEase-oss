//! M4 Task 6 acceptance: `dev.uninstall` — the approval-gated teardown
//! job. `ssh.exec` and `ssh.forward_stop` are scripted fakes (no SSH
//! and no remote `rm` ever run — the teardown happens on the box,
//! never in a test); `inventory.vps.get` and `inventory.dev.*` are the
//! real platform caps over a temp-db `Inventory`.
//!
//! Covered: the job parks at the `uninstall` checkpoint with zero
//! remote calls before approval; approval runs the generated teardown
//! script, stops the box's forwards, and removes the install row; a
//! script failure after approval propagates and leaves the row plus
//! the forward alone; a `forward_stop` failure is best-effort; the cap
//! is `destructive` + `long_running`.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use remotease_app_dev::core;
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
/// from a per-test queue, in call order. An unscripted call errors, so
/// a job that runs one command too many is caught, never silently
/// served.
struct FakeExec {
    calls: Mutex<Vec<String>>,
    inputs: Mutex<Vec<Value>>,
    replies: Mutex<VecDeque<Value>>,
}

impl FakeExec {
    fn new(replies: Vec<Value>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            inputs: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.into()),
        }
    }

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

/// Records the exact input of each call and replies with a fixed
/// result — stands in for `ssh.forward_stop`.
struct FakeCap {
    cap_name: &'static str,
    calls: Mutex<Vec<Value>>,
    reply: Result<Value, CapabilityError>,
}

impl FakeCap {
    fn new(cap_name: &'static str, reply: Value) -> Self {
        Self {
            cap_name,
            calls: Mutex::new(Vec::new()),
            reply: Ok(reply),
        }
    }

    fn failing(cap_name: &'static str, err: CapabilityError) -> Self {
        Self {
            cap_name,
            calls: Mutex::new(Vec::new()),
            reply: Err(err),
        }
    }

    fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Capability for FakeCap {
    fn name(&self) -> &'static str {
        self.cap_name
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
        self.calls.lock().unwrap().push(input);
        match &self.reply {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(e.clone()),
        }
    }
}

struct Harness {
    dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    exec: Arc<FakeExec>,
    forward_stop: Arc<FakeCap>,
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

/// `exec_replies` scripts `ssh.exec` in call order; `forward_stop`
/// answers every call with its fixed reply (or the injected error).
async fn harness(
    exec_replies: Vec<Value>,
    forward_stop_reply: Result<Value, CapabilityError>,
) -> Harness {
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
            name: "dev-box".to_string(),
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

    let exec = Arc::new(FakeExec::new(exec_replies));
    registry.register(exec.clone());
    let forward_stop = Arc::new(match forward_stop_reply {
        Ok(v) => FakeCap::new("ssh.forward_stop", v),
        Err(e) => FakeCap::failing("ssh.forward_stop", e),
    });
    registry.register(forward_stop.clone());
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::DevGetCapability));
    registry.register(Arc::new(remotease_platform_caps::DevSetCapability));
    registry.register(Arc::new(remotease_platform_caps::DevRemoveCapability));
    registry.register(Arc::new(remotease_platform_caps::DevListCapability));
    remotease_app_dev::register(&registry);

    Harness {
        dir,
        jobs,
        registry,
        exec,
        forward_stop,
        vps_id,
    }
}

/// The standard rig: teardown script succeeds; forward_stop reports 1.
async fn rig(exec_replies: Vec<Value>) -> Harness {
    harness(exec_replies, Ok(json!({ "stopped": 1 }))).await
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

/// Seed an `installed` dev row through the real cap — the state
/// `dev.uninstall` exists to tear down.
async fn seed_row(h: &Harness) {
    invoke(
        h,
        "inventory.dev.set",
        json!({
            "install": {
                "vps_id": h.vps_id,
                "flavor": "code-server",
                "version": core::CODE_SERVER_VERSION,
                "remote_port": core::REMOTE_PORT,
                "workspace": "/srv/app",
                "status": "installed",
                "installed_at": "1700000000",
            }
        }),
    )
    .await
    .unwrap();
}

async fn install_row(h: &Harness, vps_id: i64) -> Value {
    let out = invoke(h, "inventory.dev.get", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    out["install"].clone()
}

async fn invoke_uninstall(h: &Harness, input: Value) -> JobId {
    let out = invoke(h, "dev.uninstall", input).await.unwrap();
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
async fn parks_at_uninstall_gate_before_any_remote_call() {
    // The script reply sits scripted but must not be consumed until a
    // human approves: a consumed reply means an exec ran pre-gate.
    let h = rig(vec![exec_ok(
        "remotease-dev: uninstall complete — removed: lib\n",
    )])
    .await;
    seed_row(&h).await;

    let job_id = invoke_uninstall(&h, json!({ "vps_id": h.vps_id })).await;
    let state = wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "uninstall".to_string()
        }
    );

    // The gate is honest: nothing has run remotely — no exec, no
    // forward stop — and the install row still stands.
    assert!(
        h.exec.calls().is_empty(),
        "no ssh.exec may run before approval: {:?}",
        h.exec.calls()
    );
    assert!(
        h.forward_stop.calls().is_empty(),
        "no forward_stop may run before approval: {:?}",
        h.forward_stop.calls()
    );
    assert_eq!(
        install_row(&h, h.vps_id).await["status"],
        json!("installed")
    );

    h.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // Exactly one exec — the generated teardown script, base64'd.
    let calls = h.exec.calls();
    assert_eq!(calls.len(), 1, "exec calls: {calls:?}");
    let script = decode_script(&calls[0]);
    assert!(
        script.contains("remotease-code-server.service"),
        "the teardown removes the unit: {script}"
    );
    assert!(
        script.contains(".local/lib/code-server-"),
        "the teardown removes the install dir: {script}"
    );

    // The forward stop covered the whole box — tearing dev down drops
    // every tunnel to it, not just the dev port's.
    let stop_calls = h.forward_stop.calls();
    assert_eq!(stop_calls.len(), 1, "forward_stop calls: {stop_calls:?}");
    assert_eq!(stop_calls[0]["vps_id"], json!(h.vps_id));

    // The row is gone and the job reports the removal.
    assert!(
        install_row(&h, h.vps_id).await.is_null(),
        "the install row must be removed past the gate"
    );
    let result = h.jobs.result(job_id).await.unwrap().expect("job result");
    assert_eq!(result["removed"], json!(true));
}

#[tokio::test]
async fn uninstall_with_user_threads_it_to_the_teardown_exec() {
    let h = rig(vec![exec_ok(
        "remotease-dev: uninstall complete — removed: lib\n",
    )])
    .await;
    seed_row(&h).await;

    let job_id = invoke_uninstall(&h, json!({ "vps_id": h.vps_id, "user": "alice" })).await;
    wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(job_id).await.unwrap();
    wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Done)).await;

    let inputs = h.exec.inputs();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0]["user"], json!("alice"));
}

#[tokio::test]
async fn script_failure_after_approval_leaves_row_and_skips_teardown() {
    let h = rig(vec![exec_fail(1, "bash: /bin/rm: Permission denied")]).await;
    seed_row(&h).await;

    let job_id = invoke_uninstall(&h, json!({ "vps_id": h.vps_id })).await;
    wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(job_id).await.unwrap();

    let state = wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(error.contains("uninstall"), "got: {error}");

    // The teardown stops at the script: the row stays (it still
    // describes remote reality) and forward_stop never ran.
    assert_eq!(h.exec.calls().len(), 1, "exec calls: {:?}", h.exec.calls());
    assert!(
        h.forward_stop.calls().is_empty(),
        "forward_stop must not run when the script failed: {:?}",
        h.forward_stop.calls()
    );
    assert_eq!(
        install_row(&h, h.vps_id).await["status"],
        json!("installed")
    );
}

#[tokio::test]
async fn forward_stop_failure_is_best_effort() {
    // A broken forward manager must not block the teardown — the
    // tunnel dies with its owner anyway; the failure lands in the log.
    let h = harness(
        vec![exec_ok("removed: lib code-server-4.138.0\n")],
        Err(CapabilityError::Internal(
            "forward manager gone".to_string(),
        )),
    )
    .await;
    seed_row(&h).await;

    let job_id = invoke_uninstall(&h, json!({ "vps_id": h.vps_id })).await;
    wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    assert!(
        install_row(&h, h.vps_id).await.is_null(),
        "the row is removed even when forward_stop failed"
    );
    let log = h.job_log(job_id);
    assert!(
        log.contains("forward stop"),
        "the best-effort failure must be visible in the job log: {log:?}"
    );
}

#[tokio::test]
async fn no_install_row_still_runs_the_teardown() {
    // A box with no dev row may still carry leftovers — the guarded,
    // idempotent script is safe to run; only the row-removal reply
    // reports nothing was removed.
    let h = rig(vec![exec_ok("removed: nothing\n")]).await;
    let job_id = invoke_uninstall(&h, json!({ "vps_id": h.vps_id })).await;
    wait_for(&h.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    assert_eq!(h.exec.calls().len(), 1);

    let result = h.jobs.result(job_id).await.unwrap().expect("job result");
    assert_eq!(
        result["removed"],
        json!(false),
        "no row existed — the reply must not claim one was removed"
    );
}

#[tokio::test]
async fn unknown_vps_is_rejected_before_submit() {
    // Same fail-fast as dev.setup: an unknown box is a doomed job, and
    // a doomed approval gate wastes a human's click.
    let h = rig(Vec::new()).await;
    let err = invoke(&h, "dev.uninstall", json!({ "vps_id": 4242 }))
        .await
        .expect_err("unknown vps must fail");
    assert_eq!(err.code(), "not_found", "got: {err}");
    assert!(
        h.jobs.list().await.unwrap().is_empty(),
        "a rejected invoke must not leave a job row"
    );
    assert!(h.exec.calls().is_empty());
}

#[tokio::test]
async fn dev_uninstall_is_destructive_and_long_running() {
    let h = rig(Vec::new()).await;
    let meta = h
        .registry
        .list(&Actor::Human)
        .into_iter()
        .find(|m| m.name == "dev.uninstall")
        .expect("dev.uninstall is registered");
    assert!(
        meta.flags.destructive,
        "removing software and state is destructive"
    );
    assert!(meta.flags.long_running, "the remote teardown can run long");
}

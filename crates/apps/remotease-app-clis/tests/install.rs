//! M5 Task 6 acceptance (install/upgrade): `clis.install` and
//! `clis.upgrade` — durable fleet jobs driven through the registry.
//! `ssh.exec`/`ssh.probe` are scripted fakes (no SSH, no npm/pip/node
//! download ever runs — the generated scripts carry the commands but a
//! test only decodes and inspects them); `inventory.vps.get` and
//! `inventory.clis.*` are the real platform caps over a temp-db
//! `Inventory`.
//!
//! Covered: flags; unknown vps/tool rejected before submit; unreachable
//! box fails the job without an exec; install transports the generated
//! script as base64, verifies via a single-tool re-probe, and merges
//! the persisted `clis` row; aider's script is pip/uv with no node
//! toolchain; script failure fails the job and writes no row; upgrade
//! replaces the stored version.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use remotease_app_clis::core;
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
/// job that runs one command too many is caught, never silently served.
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

/// Scripted `ssh.probe`: always answers with the same reachability.
struct FakeProbe {
    reachable: bool,
}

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
        Ok(json!({ "reachable": self.reachable }))
    }
}

struct Harness {
    jobs: Jobs,
    registry: Registry,
    exec: Arc<FakeExec>,
    vps_id: i64,
    _dir: TempDir,
}

async fn harness(exec_replies: Vec<Value>, reachable: bool) -> Harness {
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
    registry.register(Arc::new(FakeProbe { reachable }));
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisGetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisSetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisMergeToolCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisRemoveCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisListCapability));
    remotease_app_clis::register(&registry);

    Harness {
        jobs,
        registry,
        exec,
        vps_id,
        _dir: dir,
    }
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

async fn invoke_job(h: &Harness, name: &str, input: Value) -> JobId {
    let out = invoke(h, name, input).await.unwrap();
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

async fn stored_tools(h: &Harness, vps_id: i64) -> Vec<Value> {
    let out = invoke(h, "inventory.clis.get", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    out["record"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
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
async fn install_and_upgrade_are_long_running_not_destructive() {
    let h = harness(Vec::new(), true).await;
    let metas = h.registry.list(&Actor::Human);
    for name in ["clis.install", "clis.upgrade"] {
        let meta = metas.iter().find(|m| m.name == name).expect(name);
        assert!(meta.flags.long_running, "{name} runs as a job");
        assert!(
            !meta.flags.destructive && !meta.flags.human_only,
            "{name} installs software the caller asked for — never gated"
        );
    }
    let meta = metas.iter().find(|m| m.name == "clis.remove").unwrap();
    assert!(meta.flags.destructive && meta.flags.long_running);
}

#[tokio::test]
async fn unknown_vps_or_tool_is_rejected_before_submit() {
    let h = harness(Vec::new(), true).await;
    let err = invoke(
        &h,
        "clis.install",
        json!({ "vps_id": 4242, "tool": "codex" }),
    )
    .await
    .expect_err("unknown vps must fail");
    assert_eq!(err.code(), "not_found", "got: {err}");

    let err = invoke(
        &h,
        "clis.install",
        json!({ "vps_id": h.vps_id, "tool": "nope" }),
    )
    .await
    .expect_err("unknown tool must fail");
    assert_eq!(err.code(), "invalid_input", "got: {err}");

    assert!(
        h.jobs.list().await.unwrap().is_empty(),
        "a rejected invoke must not leave a job row"
    );
}

#[tokio::test]
async fn unreachable_box_fails_the_job_without_exec() {
    let h = harness(Vec::new(), false).await;
    let id = invoke_job(
        &h,
        "clis.install",
        json!({ "vps_id": h.vps_id, "tool": "claude-code" }),
    )
    .await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(error.contains("unreachable"), "got: {error}");
    assert!(
        h.exec.calls().is_empty(),
        "an unreachable box must see no exec: {:?}",
        h.exec.calls()
    );
    assert!(stored_tools(&h, h.vps_id).await.is_empty());
}

#[tokio::test]
async fn install_transports_script_verifies_and_updates_the_row() {
    // install script ok → single-tool re-probe reports the version.
    let h = harness(
        vec![
            exec_ok("added 12 packages\n"),
            exec_ok("claude-code\t2.1.5 (Claude Code)\n"),
        ],
        true,
    )
    .await;
    let id = invoke_job(
        &h,
        "clis.install",
        json!({ "vps_id": h.vps_id, "tool": "claude-code" }),
    )
    .await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let calls = h.exec.calls();
    assert_eq!(calls.len(), 2, "install script + re-probe: {calls:?}");
    let script = decode_script(&calls[0]);
    assert!(
        script.contains(&format!("node-v{}-linux-", core::NODE_VERSION)),
        "managed node bootstrap missing: {script}"
    );
    assert!(script.contains("@anthropic-ai/claude-code"));
    // The re-probe is the single-tool probe, also base64'd.
    let probe = decode_script(&calls[1]);
    assert!(probe.contains("command -v claude"));
    assert!(probe.contains("claude --version"));

    let tools = stored_tools(&h, h.vps_id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], json!("claude-code"));
    assert_eq!(tools[0]["version"], json!("2.1.5 (Claude Code)"));

    let result = h.jobs.result(id).await.unwrap().expect("job result");
    assert_eq!(result["tool"], json!("claude-code"));
    assert_eq!(result["installed"], json!(true));
}

#[tokio::test]
async fn omitting_user_sends_no_user_field_unchanged() {
    let h = harness(
        vec![
            exec_ok("added 12 packages\n"),
            exec_ok("claude-code\t2.1.5 (Claude Code)\n"),
        ],
        true,
    )
    .await;
    let id = invoke_job(
        &h,
        "clis.install",
        json!({ "vps_id": h.vps_id, "tool": "claude-code" }),
    )
    .await;
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;

    for input in h.exec.inputs() {
        assert!(
            input.get("user").is_none(),
            "user field must be absent when omitted: {input:?}"
        );
    }
}

#[tokio::test]
async fn install_with_user_threads_it_to_every_ssh_exec_call() {
    let h = harness(
        vec![
            exec_ok("added 12 packages\n"),
            exec_ok("claude-code\t2.1.5 (Claude Code)\n"),
        ],
        true,
    )
    .await;
    let id = invoke_job(
        &h,
        "clis.install",
        json!({ "vps_id": h.vps_id, "tool": "claude-code", "user": "alice" }),
    )
    .await;
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;

    let inputs = h.exec.inputs();
    assert_eq!(inputs.len(), 2);
    for input in inputs {
        assert_eq!(input["user"], json!("alice"));
    }
}

#[tokio::test]
async fn aider_install_is_pip_uv_not_node() {
    let h = harness(
        vec![
            exec_ok("installed aider-chat\n"),
            exec_ok("aider\t0.86.1\n"),
        ],
        true,
    )
    .await;
    let id = invoke_job(
        &h,
        "clis.install",
        json!({ "vps_id": h.vps_id, "tool": "aider" }),
    )
    .await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let script = decode_script(&h.exec.calls()[0]);
    assert!(
        !script.contains("nodejs.org"),
        "aider never bootstraps node: {script}"
    );
    assert!(script.contains("aider-chat"));

    let tools = stored_tools(&h, h.vps_id).await;
    assert_eq!(tools[0]["name"], json!("aider"));
    assert_eq!(tools[0]["version"], json!("0.86.1"));
}

#[tokio::test]
async fn install_script_failure_fails_job_and_writes_no_row() {
    let h = harness(vec![exec_fail(1, "npm error 403 Forbidden")], true).await;
    let id = invoke_job(
        &h,
        "clis.install",
        json!({ "vps_id": h.vps_id, "tool": "codex" }),
    )
    .await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(error.contains("install"), "got: {error}");
    // The script failed — the re-probe never ran and no row claims a
    // codex install.
    assert_eq!(h.exec.calls().len(), 1);
    assert!(stored_tools(&h, h.vps_id).await.is_empty());
}

#[tokio::test]
async fn upgrade_replaces_the_stored_version() {
    // Seed a codex row through the real cap, then upgrade it.
    let h = harness(
        vec![exec_ok("changed 3 packages\n"), exec_ok("codex\t0.5.0\n")],
        true,
    )
    .await;
    invoke(
        &h,
        "inventory.clis.set",
        json!({
            "record": {
                "vps_id": h.vps_id,
                "tools": [ { "name": "codex", "version": "0.4.0" } ],
                "probed_at": "1700000000",
            }
        }),
    )
    .await
    .unwrap();

    let id = invoke_job(
        &h,
        "clis.upgrade",
        json!({ "vps_id": h.vps_id, "tool": "codex" }),
    )
    .await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let script = decode_script(&h.exec.calls()[0]);
    assert!(script.contains("@openai/codex@latest"));

    let tools = stored_tools(&h, h.vps_id).await;
    assert_eq!(tools.len(), 1, "upgrade replaces, never duplicates");
    assert_eq!(tools[0]["version"], json!("0.5.0"));
}

#[tokio::test]
async fn install_verify_absent_after_clean_script_is_an_error() {
    // The script exited 0 yet the re-probe finds no binary — the box
    // lied, and the job must not write a phantom installed row.
    let h = harness(vec![exec_ok("ok\n"), exec_ok("claude-code\t\n")], true).await;
    let id = invoke_job(
        &h,
        "clis.install",
        json!({ "vps_id": h.vps_id, "tool": "claude-code" }),
    )
    .await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(
        error.contains("not on PATH") || error.contains("verify"),
        "got: {error}"
    );
    assert!(stored_tools(&h, h.vps_id).await.is_empty());
}

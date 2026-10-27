//! M4 Task 4 acceptance: `dev.setup` — the durable code-server install
//! job driven through the registry. `ssh.exec`/`ssh.probe` are scripted
//! fakes (no SSH ever runs — the code-server download happens on the
//! box, never in a test); `inventory.vps.get` and `inventory.dev.*` are
//! the real platform caps over a temp-db `Inventory`.
//!
//! Covered: unknown vps → `not_found` before any exec; unreachable box →
//! `invalid_input` + a `failed` install row; install-script failure →
//! `failed` row + job error; success → `installed` row carrying version
//! and port; `release_url` override reaches the remote script while a
//! non-https override is rejected; healthz soft-miss still lands
//! `installed`.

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
/// from a per-test queue, in call order. An unscripted call errors, so a
/// job that runs one command too many is caught, never silently served.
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

/// `inventory.dev.set` that always fails — exercises the job's
/// failed-row write path when the write itself is broken.
struct FailSet;

#[async_trait]
impl Capability for FailSet {
    fn name(&self) -> &'static str {
        "inventory.dev.set"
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
        Err(CapabilityError::Internal("dev set unavailable".to_string()))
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

/// `exec_replies` scripts `ssh.exec` in call order; `reachable` is the
/// `ssh.probe` verdict.
async fn harness(exec_replies: Vec<Value>, reachable: bool) -> Harness {
    harness_with_dev_set(
        exec_replies,
        reachable,
        Arc::new(remotease_platform_caps::DevSetCapability),
    )
    .await
}

/// Same rig with a caller-chosen `inventory.dev.set` — a fake can make
/// the row write fail so the job's error path is observable.
async fn harness_with_dev_set(
    exec_replies: Vec<Value>,
    reachable: bool,
    dev_set: Arc<dyn Capability>,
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

    // The caps the job calls: scripted ssh.*, real inventory/dev rows.
    let exec = Arc::new(FakeExec::new(exec_replies));
    registry.register(exec.clone());
    registry.register(Arc::new(FakeProbe { reachable }));
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::DevGetCapability));
    registry.register(dev_set);
    registry.register(Arc::new(remotease_platform_caps::DevRemoveCapability));
    registry.register(Arc::new(remotease_platform_caps::DevListCapability));
    remotease_app_dev::register(&registry);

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

async fn invoke_setup(h: &Harness, input: Value) -> JobId {
    let out = invoke(h, "dev.setup", input).await.unwrap();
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

async fn install_row(h: &Harness, vps_id: i64) -> Value {
    let out = invoke(h, "inventory.dev.get", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    out["install"].clone()
}

/// `{exit_code, stdout, stderr}` shaped like a real `ssh.exec` reply.
fn exec_ok(stdout: &str) -> Value {
    json!({ "exit_code": 0, "stdout": stdout, "stderr": "" })
}

fn exec_fail(code: i64, stderr: &str) -> Value {
    json!({ "exit_code": code, "stdout": "", "stderr": stderr })
}

/// The happy-path script: `uname -m` → install ok → verify reports a pid
/// (pgrep) and a healthy curl (exit 0).
fn happy_replies() -> Vec<Value> {
    vec![
        exec_ok("x86_64\n"),
        exec_ok(
            "remotease-dev: install complete — 127.0.0.1:8080\n\
             remotease-dev: release-dir=code-server-4.98.0-linux-amd64\n",
        ),
        exec_ok("4242\n"),
    ]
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
async fn unknown_vps_is_not_found_before_any_exec() {
    let h = harness(Vec::new(), true).await;
    let err = invoke(&h, "dev.setup", json!({ "vps_id": 4242 }))
        .await
        .expect_err("unknown vps must fail");
    assert_eq!(err.code(), "not_found", "got: {err}");
    assert!(
        h.exec.calls().is_empty(),
        "no ssh.exec may run for an unknown box: {:?}",
        h.exec.calls()
    );
    assert!(
        h.jobs.list().await.unwrap().is_empty(),
        "a rejected invoke must not leave a job row"
    );
}

#[tokio::test]
async fn unreachable_box_fails_invalid_input_and_marks_failed() {
    let h = harness(Vec::new(), false).await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(
        error.contains("unreachable"),
        "failure must say the box was unreachable: {error}"
    );
    assert!(
        h.exec.calls().is_empty(),
        "an unreachable box must see no exec: {:?}",
        h.exec.calls()
    );
    // The attempt is recorded as a failed install row.
    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["status"], json!("failed"));
    assert_eq!(row["flavor"], json!("code-server"));
}

#[tokio::test]
async fn install_script_failure_marks_failed_row() {
    let h = harness(
        vec![exec_ok("x86_64\n"), exec_fail(1, "curl: (22) 404")],
        true,
    )
    .await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(error.contains("install"), "got: {error}");
    // The probe, uname, and install ran — verify never did.
    let calls = h.exec.calls();
    assert_eq!(calls.len(), 2, "exec calls: {calls:?}");
    assert_eq!(calls[0], "uname -m");
    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["status"], json!("failed"));
}

#[tokio::test]
async fn failed_repeat_setup_preserves_installed_row() {
    // A reinstall that dies mid-way must not flip a working install to
    // `failed` — *once the box proves the recorded release still serves
    // the port* (the third scripted exec is that verification).
    let h = harness(
        vec![
            exec_ok("x86_64\n"),
            exec_fail(1, "curl: (22) 404"),
            exec_ok("4242\n"),
        ],
        true,
    )
    .await;
    invoke(
        &h,
        "inventory.dev.set",
        json!({
            "install": core::install_record(
                h.vps_id,
                None,
                "installed",
                "4.98.0",
                Some("code-server-4.98.0-linux-amd64"),
            )
        }),
    )
    .await
    .unwrap();

    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    assert!(matches!(state, JobState::Failed { .. }));

    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["status"], json!("installed"), "row: {row}");
    assert_eq!(row["version"], json!("4.98.0"));
    assert!(
        h.job_log(id).contains("prior installed row preserved"),
        "job log: {}",
        h.job_log(id)
    );
}

#[tokio::test]
async fn failed_repeat_setup_marks_failed_when_prior_release_is_gone() {
    // The install script's `rm -rf` of the release dir can leave a
    // failed reinstall with the recorded release no longer serving —
    // the preserved-`installed` path must not apply then: the row
    // honestly records the attempt as `failed`.
    let h = harness(
        vec![
            exec_ok("x86_64\n"),
            exec_fail(1, "tar: unexpected EOF"),
            exec_fail(1, ""), // release-dir verify: nothing serves
        ],
        true,
    )
    .await;
    invoke(
        &h,
        "inventory.dev.set",
        json!({
            "install": core::install_record(
                h.vps_id,
                None,
                "installed",
                "4.98.0",
                Some("code-server-4.98.0-linux-amd64"),
            )
        }),
    )
    .await
    .unwrap();

    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    assert!(matches!(state, JobState::Failed { .. }));

    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["status"], json!("failed"), "row: {row}");
    assert!(
        h.job_log(id).contains("no longer serves"),
        "job log: {}",
        h.job_log(id)
    );
}

#[tokio::test]
async fn success_records_installed_row_and_transports_script_as_base64() {
    let h = harness(happy_replies(), true).await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id, "workspace": "/srv/app" })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let calls = h.exec.calls();
    assert_eq!(calls.len(), 3, "exec calls: {calls:?}");
    assert_eq!(calls[0], "uname -m");
    let script = decode_script(&calls[1]);
    assert!(
        script.contains(&format!(
            "code-server-{}-linux-amd64.tar.gz",
            core::CODE_SERVER_VERSION
        )),
        "default pinned release reaches the script"
    );
    assert!(calls[2].contains("pgrep"), "verify probes the process");

    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["flavor"], json!("code-server"));
    assert_eq!(row["version"], json!(core::CODE_SERVER_VERSION));
    assert_eq!(row["remote_port"], json!(8080));
    assert_eq!(row["status"], json!("installed"));
    assert_eq!(row["workspace"], json!("/srv/app"));
    assert!(row["installed_at"].as_str().is_some());
}

#[tokio::test]
async fn omitting_user_sends_no_user_field_unchanged() {
    let h = harness(happy_replies(), true).await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id })).await;
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;

    for input in h.exec.inputs() {
        assert!(
            input.get("user").is_none(),
            "user field must be absent when omitted: {input:?}"
        );
    }
}

#[tokio::test]
async fn setup_with_user_threads_it_to_every_ssh_exec_call() {
    let h = harness(happy_replies(), true).await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id, "user": "alice" })).await;
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;

    let inputs = h.exec.inputs();
    assert_eq!(inputs.len(), 3);
    for input in inputs {
        assert_eq!(input["user"], json!("alice"));
    }
}

#[tokio::test]
async fn release_url_override_reaches_script_and_bad_url_is_rejected() {
    let override_url = "https://example.test/fixtures/code-server-test.tar.gz";
    let h = harness(happy_replies(), true).await;
    let id = invoke_setup(
        &h,
        json!({ "vps_id": h.vps_id, "release_url": override_url }),
    )
    .await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    let script = decode_script(&h.exec.calls()[1]);
    assert!(
        script.contains(override_url),
        "the override must reach the remote script"
    );

    // A non-https override is refused at parse time — no job, no exec.
    let err = invoke(
        &h,
        "dev.setup",
        json!({ "vps_id": h.vps_id, "release_url": "http://evil.test/x.tar.gz" }),
    )
    .await
    .expect_err("non-https release_url must be rejected");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
}

#[tokio::test]
async fn healthz_soft_miss_still_lands_installed() {
    // pgrep reports a pid but the healthz curl fails (exit ≠ 0 on the
    // composite verify command) — a fresh box still booting its service
    // is a soft miss, not a job failure.
    let h = harness(
        vec![
            exec_ok("x86_64\n"),
            exec_ok(""),
            json!({
                "exit_code": 7,
                "stdout": "4242\n",
                "stderr": "curl: (7) connection refused",
            }),
        ],
        true,
    )
    .await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["status"], json!("installed"));
}

#[tokio::test]
async fn dev_setup_is_long_running_not_destructive() {
    let h = harness(Vec::new(), true).await;
    let meta = h
        .registry
        .list(&Actor::Human)
        .into_iter()
        .find(|m| m.name == "dev.setup")
        .expect("dev.setup is registered");
    assert!(meta.flags.long_running);
    assert!(
        !meta.flags.destructive && !meta.flags.human_only,
        "setup installs software the caller asked for — never gated"
    );
}

#[tokio::test]
async fn non_ascii_stderr_is_clipped_not_panicked() {
    // Remote stderr is arbitrary bytes — a localized error near the
    // clip boundary must not panic the job. (A byte-indexed tail slice
    // panics when the boundary lands inside a multibyte char: with
    // 300 `é` + `a` the 401st byte is mid-char.)
    let stderr = format!("{}a", "é".repeat(300));
    let h = harness(vec![exec_ok("x86_64\n"), exec_fail(1, &stderr)], true).await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(
        error.contains("install script failed"),
        "the job must fail cleanly, not panic: {error}"
    );
    // The row still records the failed attempt.
    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["status"], json!("failed"));
}

#[tokio::test]
async fn release_url_override_records_what_was_installed() {
    // With a `release_url` override the install row's `version` must
    // describe the override — recording the pinned default would lie
    // about what's on the box.
    let versioned = "https://example.test/dl/code-server-9.9.9-linux-amd64.tar.gz";
    let h = harness(happy_replies(), true).await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id, "release_url": versioned })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["version"], json!("9.9.9"));

    // A tarball whose name isn't release-shaped records the file name
    // it installed — still never the pinned version.
    let custom = "https://example.test/fixtures/fake-code-server.tar.gz";
    let h = harness(happy_replies(), true).await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id, "release_url": custom })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["version"], json!("fake-code-server.tar.gz"));

    // A failed attempt records the override's version too.
    let h = harness(Vec::new(), false).await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id, "release_url": versioned })).await;
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let row = install_row(&h, h.vps_id).await;
    assert_eq!(row["status"], json!("failed"));
    assert_eq!(row["version"], json!("9.9.9"));
}

#[tokio::test]
async fn failed_row_write_failure_is_logged() {
    // When the `failed`-row write itself fails, the job log must say
    // so — a `let _ =` drop leaves the attempt invisible.
    let h = harness_with_dev_set(Vec::new(), false, Arc::new(FailSet)).await;
    let id = invoke_setup(&h, json!({ "vps_id": h.vps_id })).await;
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    // The original failure still surfaces as the job error.
    assert!(error.contains("unreachable"), "got: {error}");
    let log = h.job_log(id);
    assert!(
        log.contains("failed to record the failed install row"),
        "the dropped write must land in the job log: {log:?}"
    );
}

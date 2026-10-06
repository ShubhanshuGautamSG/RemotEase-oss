//! M5 Task 7 acceptance (wasm twin): the `clis` app running as a
//! wasm32-wasip1 plugin must produce identical external behavior to the
//! in-tree registration — same capability names, same schemas and flags,
//! same probe/persist list, same install/upgrade jobs, same
//! approval-gated remove.
//!
//! `src/bin/clis_plugin.rs` is compiled for `wasm32-wasip1` on demand via
//! `cargo build --target wasm32-wasip1`. If the target or bin is absent
//! the tests skip gracefully (eprintln + early return) — the environment
//! blueprint provides the target, so a skip on a provisioned machine is
//! a red flag.
//!
//! Every `cap_call` the guest makes lands on scripted fakes
//! (`ssh.exec`/`ssh.probe`) or the real `inventory.*` caps over a
//! temp-db `Inventory`: no SSH, no node/npm/uv/pip download ever runs —
//! the generated scripts carry the commands but a test only decodes and
//! inspects them.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use remotease_app_clis::core;
use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_plugins::{PlatformServices, PluginCapability, PluginHost};
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, Registry,
};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

/// Build `clis_plugin` for wasm32-wasip1 and return its .wasm path.
/// `None` (with an eprintln) only when the wasm32-wasip1 target itself
/// is not installed — any other build failure (missing bin, compile
/// error) fails the test: this environment provides the target.
fn build_plugin() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let target_dir = manifest_dir.join("target-wasm");
    let artifact = target_dir
        .join("wasm32-wasip1")
        .join("debug")
        .join("clis_plugin.wasm");

    let output = Command::new(env!("CARGO"))
        .arg("build")
        .arg("--manifest-path")
        .arg(manifest_dir.join("Cargo.toml"))
        .arg("--target")
        .arg("wasm32-wasip1")
        .arg("--bin")
        .arg("clis_plugin")
        .arg("--target-dir")
        .arg(&target_dir)
        .output()
        .expect("spawn cargo build");
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("may not be installed") || stderr.contains("target may not be installed")
        {
            eprintln!("skipping: wasm32-wasip1 target not installed");
            return None;
        }
        panic!("clis_plugin wasm build failed:\n{stderr}");
    }
    assert!(artifact.exists(), "wasm artifact missing: {artifact:?}");
    Some(artifact)
}

/// All tests in this binary share one guest build — concurrent `cargo
/// build`s against the same `target-wasm` dir race on some runners.
fn plugin_wasm() -> Option<PathBuf> {
    static WASM: OnceLock<Option<PathBuf>> = OnceLock::new();
    WASM.get_or_init(build_plugin).clone()
}

/// Scripted `ssh.exec`: records every command the guest sends and
/// replies from a per-test queue, in call order. An unscripted call
/// errors, so a job that runs one command too many is caught, never
/// silently served.
struct FakeExec {
    calls: Mutex<Vec<String>>,
    replies: Mutex<VecDeque<Value>>,
}

impl FakeExec {
    fn new(replies: Vec<Value>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.into()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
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

struct Rig {
    dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    exec: Arc<FakeExec>,
    vps_id: i64,
    /// The loaded plugin's manifest — asserted on in the decl test.
    manifest: remotease_plugin_abi::PluginManifest,
}

impl Rig {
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

/// The platform the clis guest sees: the scripted `ssh.*` fakes plus the
/// real `inventory.*` caps — and the plugin's own `clis.*` adapters on
/// the registry, the same spine serve() builds when
/// `REMOTEASE_CLIS_AS_PLUGIN` swaps registration.
async fn rig(exec_replies: Vec<Value>, reachable: bool) -> Option<Rig> {
    let wasm = plugin_wasm()?;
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

    // The caps the guest's required_caps names: scripted ssh.* fakes,
    // real inventory rows.
    let exec = Arc::new(FakeExec::new(exec_replies));
    registry.register(exec.clone());
    registry.register(Arc::new(FakeProbe { reachable }));
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisGetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisSetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisMergeToolCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisRemoveCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisListCapability));

    let host = Arc::new(PluginHost::new().expect("PluginHost::new"));
    let handle = host.load(&wasm).await.expect("load clis plugin");
    let services = Arc::new(PlatformServices::new(
        registry.clone(),
        inventory.clone(),
        handle.manifest.clone(),
        host.clone(),
        Arc::new(jobs.detached()),
    ));
    for cap in PluginCapability::adapters(&handle, &host, &services) {
        registry.register(cap);
    }

    Some(Rig {
        dir,
        jobs,
        registry,
        exec,
        vps_id,
        manifest: handle.manifest.clone(),
    })
}

async fn invoke(rig: &Rig, name: &str, input: Value) -> Result<Value, CapabilityError> {
    rig.registry.invoke(Actor::Human, name, input).await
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

/// Seed a `clis` row through the real cap — the state `clis.remove`
/// exists to tear down.
async fn seed_row(rig: &Rig) {
    invoke(
        rig,
        "inventory.clis.set",
        json!({
            "record": {
                "vps_id": rig.vps_id,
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

async fn stored_tools(rig: &Rig, vps_id: i64) -> Vec<Value> {
    let out = invoke(rig, "inventory.clis.get", json!({ "vps_id": vps_id }))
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

// ── manifest: the guest's declared contract ──────────────────────────

#[tokio::test]
async fn wasm_manifest_matches_the_native_app() {
    let Some(rig) = rig(Vec::new(), true).await else {
        return;
    };
    let manifest = &rig.manifest;
    assert_eq!(manifest.id, "clis");
    assert_eq!(manifest.abi, 1);

    let names: Vec<&str> = manifest
        .capabilities
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["clis.list", "clis.install", "clis.upgrade", "clis.remove"]
    );

    // Parity with the in-tree registration: every declared name, schema,
    // and flag must equal what `capabilities()` installs natively — the
    // two shells cannot drift because both come from `core::schema`.
    for cap in remotease_app_clis::capabilities() {
        let decl = manifest
            .capabilities
            .iter()
            .find(|c| c.name == cap.name())
            .unwrap_or_else(|| panic!("{} not declared", cap.name()));
        let schema = cap.schema();
        let flags = cap.flags();
        assert_eq!(
            decl.schema.input,
            schema.input,
            "{} input schema",
            cap.name()
        );
        assert_eq!(
            decl.schema.output,
            schema.output,
            "{} output schema",
            cap.name()
        );
        assert_eq!(
            decl.flags.destructive,
            flags.destructive,
            "{} destructive flag",
            cap.name()
        );
        assert_eq!(
            decl.flags.human_only,
            flags.human_only,
            "{} human_only flag",
            cap.name()
        );
        assert_eq!(
            decl.flags.long_running,
            flags.long_running,
            "{} long_running flag",
            cap.name()
        );
    }

    let decl = |name: &str| {
        manifest
            .capabilities
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("{name} not declared"))
    };
    // `clis.remove` removes software: destructive + long-running, gated
    // at `remove` like the native RemoveJob's destructive_steps.
    let remove = decl("clis.remove");
    assert!(remove.flags.destructive);
    assert!(remove.flags.long_running);
    assert_eq!(
        remove.gated_steps.as_deref(),
        Some([core::REMOVE_STEP.to_string()].as_slice())
    );
    // install/upgrade are durable jobs but not gated — they install what
    // the caller asked for. list is a plain cap.
    for name in ["clis.install", "clis.upgrade"] {
        let d = decl(name);
        assert!(d.flags.long_running, "{name} runs as a job");
        assert!(!d.flags.destructive, "{name} is never gated");
    }
    for name in ["clis.list", "clis.install", "clis.upgrade"] {
        assert!(
            decl(name).gated_steps.is_none(),
            "{name} declares no approval gates"
        );
    }

    // The cap_call allowlist is exactly what the guest calls — the
    // plan's declared set, nothing ambient.
    let mut required = manifest.required_caps.clone();
    required.sort();
    let mut expected = vec![
        "ssh.exec",
        "ssh.probe",
        "inventory.vps.get",
        "inventory.clis.get",
        "inventory.clis.set",
        "inventory.clis.merge_tool",
    ];
    expected.sort();
    assert_eq!(required, expected);
}

// ── clis.list through the guest ──────────────────────────────────────

#[tokio::test]
async fn wasm_clis_list_probes_and_persists_the_row() {
    let probe_stdout = "\
claude-code\t2.1.5 (Claude Code)
codex\t
gemini-cli\t-
aider\t0.86.1
";
    let Some(rig) = rig(vec![exec_ok(probe_stdout)], true).await else {
        return;
    };

    let out = invoke(&rig, "clis.list", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();

    // The reply reports every catalog tool, installed or not.
    let tools = out["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), core::CATALOG.len());
    assert_eq!(tools[0]["name"], json!("claude-code"));
    assert_eq!(tools[0]["installed"], json!(true));
    assert_eq!(tools[0]["version"], json!("2.1.5 (Claude Code)"));
    assert_eq!(tools[1]["name"], json!("codex"));
    assert_eq!(tools[1]["installed"], json!(false));

    // One exec: the generated composite probe, base64'd onto bash.
    let calls = rig.exec.calls();
    assert_eq!(calls.len(), 1, "exec calls: {calls:?}");
    let script = decode_script(&calls[0]);
    assert!(script.contains("command -v claude"));
    assert!(script.contains("command -v aider"));

    // The persisted row carries installed tools only — codex's empty
    // probe field is absent, gemini-cli's `-` is installed-unversioned.
    let stored = stored_tools(&rig, rig.vps_id).await;
    assert_eq!(stored.len(), 3, "stored row: {stored:?}");
    assert!(stored.iter().all(|t| t["name"] != json!("codex")));
}

#[tokio::test]
async fn wasm_clis_list_unreachable_box_is_invalid_input() {
    let Some(rig) = rig(Vec::new(), false).await else {
        return;
    };
    let err = invoke(&rig, "clis.list", json!({ "vps_id": rig.vps_id }))
        .await
        .expect_err("an unreachable box must fail");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
    assert!(
        rig.exec.calls().is_empty(),
        "an unreachable box must see no exec: {:?}",
        rig.exec.calls()
    );
    assert!(
        stored_tools(&rig, rig.vps_id).await.is_empty(),
        "no row write — the last honest probe survives"
    );
}

// ── clis.install / clis.upgrade through the guest ────────────────────

#[tokio::test]
async fn wasm_clis_install_runs_the_job_through_cap_calls() {
    let Some(rig) = rig(
        vec![
            exec_ok("added 12 packages\n"),
            exec_ok("claude-code\t2.1.5 (Claude Code)\n"),
        ],
        true,
    )
    .await
    else {
        return;
    };

    let out = invoke(
        &rig,
        "clis.install",
        json!({ "vps_id": rig.vps_id, "tool": "claude-code" }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));

    // Not approval-gated: the job runs straight to Done.
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // The in-job invoke drives the same sequence as the native job:
    // generated install script → single-tool re-probe.
    let calls = rig.exec.calls();
    assert_eq!(calls.len(), 2, "exec calls: {calls:?}");
    let script = decode_script(&calls[0]);
    assert!(
        script.contains(&format!("node-v{}-linux-", core::NODE_VERSION)),
        "managed node bootstrap missing: {script}"
    );
    assert!(script.contains("@anthropic-ai/claude-code"));
    let probe = decode_script(&calls[1]);
    assert!(probe.contains("command -v claude"));

    // The row the job merged through `inventory.clis.set`.
    let tools = stored_tools(&rig, rig.vps_id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], json!("claude-code"));
    assert_eq!(tools[0]["version"], json!("2.1.5 (Claude Code)"));

    let result = rig.jobs.result(job_id).await.unwrap().expect("job result");
    assert_eq!(result["tool"], json!("claude-code"));
    assert_eq!(result["installed"], json!(true));
}

#[tokio::test]
async fn wasm_clis_upgrade_replaces_the_stored_version() {
    let Some(rig) = rig(
        vec![exec_ok("changed 3 packages\n"), exec_ok("codex\t0.5.0\n")],
        true,
    )
    .await
    else {
        return;
    };
    seed_row(&rig).await;

    let out = invoke(
        &rig,
        "clis.upgrade",
        json!({ "vps_id": rig.vps_id, "tool": "codex" }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let script = decode_script(&rig.exec.calls()[0]);
    assert!(script.contains("@openai/codex@latest"));

    let tools = stored_tools(&rig, rig.vps_id).await;
    let codex = tools
        .iter()
        .find(|t| t["name"] == json!("codex"))
        .expect("codex still recorded");
    assert_eq!(codex["version"], json!("0.5.0"), "upgrade replaces");
    assert_eq!(tools.len(), 2, "the sibling tool survives the merge");
}

// ── clis.remove through the guest ────────────────────────────────────

#[tokio::test]
async fn wasm_clis_remove_parks_at_remove_then_tears_down() {
    let Some(rig) = rig(
        vec![
            exec_ok("remotease-clis: remove complete\n"),
            exec_ok("claude-code\t\n"),
        ],
        true,
    )
    .await
    else {
        return;
    };
    seed_row(&rig).await;

    let out = invoke(
        &rig,
        "clis.remove",
        json!({ "vps_id": rig.vps_id, "tool": "claude-code" }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));

    // The job parks at `remove` — the approval gate — before any remote
    // exec runs.
    let state = wait_for(&rig.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "remove".to_string()
        }
    );
    assert!(
        rig.exec.calls().is_empty(),
        "no ssh.exec may run before approval: {:?}",
        rig.exec.calls()
    );
    assert_eq!(
        stored_tools(&rig, rig.vps_id).await.len(),
        2,
        "the row still stands before approval"
    );

    rig.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // Past the gate: the teardown script ran (base64 transport), the
    // tool was re-probed, and the row was rewritten to the observed
    // state — claude-code dropped, codex kept.
    let calls = rig.exec.calls();
    assert_eq!(calls.len(), 2, "exec calls: {calls:?}");
    let script = decode_script(&calls[0]);
    assert!(
        script.contains("npm uninstall -g") && script.contains("@anthropic-ai/claude-code"),
        "the generated teardown ran: {script}"
    );
    let probe = decode_script(&calls[1]);
    assert!(probe.contains("command -v claude"));

    let tools = stored_tools(&rig, rig.vps_id).await;
    assert_eq!(tools.len(), 1, "stored row: {tools:?}");
    assert_eq!(tools[0]["name"], json!("codex"));

    let result = rig.jobs.result(job_id).await.unwrap().expect("job result");
    assert_eq!(result["tool"], json!("claude-code"));
    assert_eq!(result["installed"], json!(false));
}

#[tokio::test]
async fn wasm_clis_remove_survivor_stays_recorded() {
    // A binary outside the managed prefix survives the teardown — the
    // row must keep describing reality and the log must say so.
    let Some(rig) = rig(
        vec![
            exec_ok("remotease-clis: remove complete\n"),
            exec_ok("claude-code\t2.1.5\n"),
        ],
        true,
    )
    .await
    else {
        return;
    };
    seed_row(&rig).await;

    let out = invoke(
        &rig,
        "clis.remove",
        json!({ "vps_id": rig.vps_id, "tool": "claude-code" }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));
    wait_for(&rig.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    rig.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    assert_eq!(
        stored_tools(&rig, rig.vps_id).await.len(),
        2,
        "still installed — the row stays honest"
    );
    let log = rig.job_log(job_id);
    assert!(
        log.contains("still present") || log.contains("still installed"),
        "the surviving binary must land in the job log: {log:?}"
    );
}

//! The `herdr` plugin driven through the real plugin host: manifest,
//! status/recorded kv, install job, and the approval-gated remove.
//!
//! `src/bin/herdr_plugin.rs` is compiled for `wasm32-wasip1` on demand via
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

/// Build `herdr_plugin` for wasm32-wasip1 and return its .wasm path.
/// `None` (with an eprintln) only when the wasm32-wasip1 target itself
/// is not installed — any other build failure (missing bin, compile
/// error) fails the test: this environment provides the target.
fn build_plugin() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let target_dir = manifest_dir.join("target-wasm");
    let artifact = target_dir
        .join("wasm32-wasip1")
        .join("debug")
        .join("herdr_plugin.wasm");

    let output = Command::new(env!("CARGO"))
        .arg("build")
        .arg("--manifest-path")
        .arg(manifest_dir.join("Cargo.toml"))
        .arg("--target")
        .arg("wasm32-wasip1")
        .arg("--bin")
        .arg("herdr_plugin")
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
        panic!("herdr_plugin wasm build failed:\n{stderr}");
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
    fn name(&self) -> &str {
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
    fn name(&self) -> &str {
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
    registry.register(Arc::new(remotease_platform_caps::VpsListCapability));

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

fn script_of(rig: &Rig, i: usize) -> String {
    decode_script(&rig.exec.calls()[i])
}

#[tokio::test]
async fn manifest_declares_the_five_capabilities_and_gates_remove() {
    let Some(rig) = rig(Vec::new(), true).await else {
        return;
    };
    let m = &rig.manifest;
    assert_eq!(m.id, "herdr");
    let mut names: Vec<_> = m.capabilities.iter().map(|c| c.name.as_str()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "herdr.install",
            "herdr.recorded",
            "herdr.remove",
            "herdr.status",
            "herdr.upgrade"
        ]
    );
    let mut caps = m.required_caps.clone();
    caps.sort();
    assert_eq!(
        caps,
        [
            "inventory.vps.get",
            "inventory.vps.list",
            "ssh.exec",
            "ssh.probe"
        ]
    );
    let remove = m
        .capabilities
        .iter()
        .find(|c| c.name == "herdr.remove")
        .unwrap();
    assert!(remove.flags.destructive);
    assert_eq!(
        remove.gated_steps.as_deref(),
        Some(&["remove".to_string()][..])
    );
}

#[tokio::test]
async fn status_probes_and_remembers_the_box() {
    let Some(rig) = rig(vec![exec_ok("core\therdr-core 0.2.0\nhc\tyes\n")], true).await else {
        return;
    };
    let out = invoke(&rig, "herdr.status", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["installed"], true);
    assert_eq!(out["version"], "herdr-core 0.2.0");
    assert_eq!(out["hc_available"], true);

    // `recorded` answers from the plugin's kv — no further ssh.exec.
    let rec = invoke(&rig, "herdr.recorded", json!({})).await.unwrap();
    assert_eq!(rec["boxes"].as_array().unwrap().len(), 1);
    assert_eq!(rec["boxes"][0]["vps_id"], rig.vps_id);
    assert_eq!(rig.exec.calls().len(), 1);
}

#[tokio::test]
async fn status_on_an_unreachable_box_is_invalid_input() {
    let Some(rig) = rig(Vec::new(), false).await else {
        return;
    };
    let err = invoke(&rig, "herdr.status", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)), "{err:?}");
    assert!(rig.exec.calls().is_empty());
}

#[tokio::test]
async fn status_on_an_unknown_box_is_not_found_and_runs_nothing() {
    let Some(rig) = rig(Vec::new(), true).await else {
        return;
    };
    let err = invoke(&rig, "herdr.status", json!({ "vps_id": 9999 }))
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::NotFound(_)), "{err:?}");
    assert!(rig.exec.calls().is_empty());
}

#[tokio::test]
async fn install_runs_as_an_ungated_job_and_verifies() {
    let Some(rig) = rig(
        vec![
            exec_ok("hc 0.2.0 installed into /home/u/.local/bin/herdr-core.\n"),
            exec_ok("core\therdr-core 0.2.0\nhc\tyes\n"),
        ],
        true,
    )
    .await
    else {
        return;
    };
    let out = invoke(
        &rig,
        "herdr.install",
        json!({ "vps_id": rig.vps_id, "version": "0.2.0" }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    assert_eq!(rig.exec.calls().len(), 2, "install script then re-probe");
    let script = script_of(&rig, 0);
    assert!(script.contains("HC_VERSION='0.2.0'"), "{script}");
    assert!(script.contains("https://releases.herdr.dev/core/install.sh"));
    assert!(rig.job_log(job_id).contains("install complete"));

    let rec = invoke(&rig, "herdr.recorded", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();
    assert_eq!(rec["boxes"][0]["installed"], true);
}

#[tokio::test]
async fn install_fails_when_the_binary_is_still_absent_after_a_clean_exit() {
    let Some(rig) = rig(vec![exec_ok(""), exec_ok("core\t\nhc\tno\n")], true).await else {
        return;
    };
    let out = invoke(&rig, "herdr.install", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();
    let job_id = JobId(out["job_id"].as_i64().unwrap());
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Failed { .. })).await;
    assert!(matches!(state, JobState::Failed { .. }), "{state:?}");
}

#[tokio::test]
async fn install_rejects_a_hostile_version_before_any_job_exists() {
    let Some(rig) = rig(Vec::new(), true).await else {
        return;
    };
    let err = invoke(
        &rig,
        "herdr.install",
        json!({ "vps_id": rig.vps_id, "version": "1.2.3; rm -rf /" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CapabilityError::InvalidInput(_)), "{err:?}");
    assert!(rig.exec.calls().is_empty());
}

#[tokio::test]
async fn remove_parks_at_the_gate_then_tears_down_after_approval() {
    let Some(rig) = rig(
        vec![
            exec_ok("remotease-herdr: removed\n"),
            exec_ok("core\t\nhc\tno\n"),
        ],
        true,
    )
    .await
    else {
        return;
    };
    let out = invoke(&rig, "herdr.remove", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();
    let job_id = JobId(out["job_id"].as_i64().unwrap());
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
    assert!(rig.exec.calls().is_empty(), "no ssh.exec before approval");

    rig.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    assert!(script_of(&rig, 0).contains("rm -f"));

    let rec = invoke(&rig, "herdr.recorded", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();
    assert_eq!(rec["boxes"][0]["installed"], false);
}

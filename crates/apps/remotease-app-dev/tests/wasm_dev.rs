//! M4 Task 7 acceptance (wasm twin): the `dev` app running as a
//! wasm32-wasip1 plugin must produce identical external behavior to the
//! in-tree registration — same capability names, same schemas and flags,
//! same install job, same forward URL, same approval-gated uninstall.
//!
//! `src/bin/dev_plugin.rs` is compiled for `wasm32-wasip1` on demand via
//! `cargo build --target wasm32-wasip1`. If the target or bin is absent
//! the tests skip gracefully (eprintln + early return) — the environment
//! blueprint provides the target, so a skip on a provisioned machine is
//! a red flag.
//!
//! Every `cap_call` the guest makes lands on scripted fakes
//! (`ssh.exec`/`ssh.probe`/`ssh.forward`/`ssh.forward_status`/
//! `ssh.forward_stop`/`vps.profile.write`) or the real `inventory.*`
//! caps over a temp-db `Inventory`: no SSH, no tunnel, no file writes,
//! and no code-server download ever run — the download happens on the
//! box, never host-side.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use remotease_app_dev::core;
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

/// Build `dev_plugin` for wasm32-wasip1 and return its .wasm path.
/// `None` (with an eprintln) only when the wasm32-wasip1 target itself
/// is not installed — any other build failure (missing bin, compile
/// error) fails the test: this environment provides the target.
fn build_plugin() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let target_dir = manifest_dir.join("target-wasm");
    let artifact = target_dir
        .join("wasm32-wasip1")
        .join("debug")
        .join("dev_plugin.wasm");

    let output = Command::new(env!("CARGO"))
        .arg("build")
        .arg("--manifest-path")
        .arg(manifest_dir.join("Cargo.toml"))
        .arg("--target")
        .arg("wasm32-wasip1")
        .arg("--bin")
        .arg("dev_plugin")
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
        panic!("dev_plugin wasm build failed:\n{stderr}");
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

/// Records the exact input of each call and replies with a fixed
/// result — stands in for `ssh.forward`, `ssh.forward_status`,
/// `ssh.forward_stop`, and `vps.profile.write`.
struct FakeCap {
    cap_name: &'static str,
    calls: Mutex<Vec<Value>>,
    reply: Value,
}

impl FakeCap {
    fn new(cap_name: &'static str, reply: Value) -> Self {
        Self {
            cap_name,
            calls: Mutex::new(Vec::new()),
            reply,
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
        Ok(self.reply.clone())
    }
}

struct Rig {
    _dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    exec: Arc<FakeExec>,
    forward: Arc<FakeCap>,
    forward_status: Arc<FakeCap>,
    forward_stop: Arc<FakeCap>,
    profile_write: Arc<FakeCap>,
    vps_id: i64,
    /// The loaded plugin's manifest — asserted on in the decl test.
    manifest: remotease_plugin_abi::PluginManifest,
}

/// The platform the dev guest sees: the scripted `ssh.*`/
/// `vps.profile.write` fakes plus the real `inventory.*` caps — and the
/// plugin's own `dev.*` adapters on the registry, the same spine
/// serve() builds when `REMOTEASE_DEV_AS_PLUGIN` swaps registration.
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

    // The caps the guest's required_caps names: scripted ssh.* +
    // vps.profile.write fakes, real inventory/dev rows. `vps.profile.write`
    // answers the derived `remotease-<name>` host alias like the real cap.
    let exec = Arc::new(FakeExec::new(exec_replies));
    registry.register(exec.clone());
    registry.register(Arc::new(FakeProbe { reachable }));
    let forward = Arc::new(FakeCap::new(
        "ssh.forward",
        json!({ "local_port": 42000, "url": "http://127.0.0.1:42000" }),
    ));
    registry.register(forward.clone());
    let forward_status = Arc::new(FakeCap::new(
        "ssh.forward_status",
        json!({
            "forward": { "local_port": 42000, "url": "http://127.0.0.1:42000" }
        }),
    ));
    registry.register(forward_status.clone());
    let forward_stop = Arc::new(FakeCap::new("ssh.forward_stop", json!({ "stopped": 1 })));
    registry.register(forward_stop.clone());
    let profile_write = Arc::new(FakeCap::new(
        "vps.profile.write",
        json!({
            "vps_id": 0,
            "host": "remotease-dev-box",
            "path": "/home/u/.ssh/config.d/remotease-dev-box",
            "key_path": "/home/u/.remotease/keys/remotease-dev-box",
        }),
    ));
    registry.register(profile_write.clone());
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::VpsListCapability));
    registry.register(Arc::new(remotease_platform_caps::DevGetCapability));
    registry.register(Arc::new(remotease_platform_caps::DevSetCapability));
    registry.register(Arc::new(remotease_platform_caps::DevRemoveCapability));
    registry.register(Arc::new(remotease_platform_caps::DevListCapability));

    let host = Arc::new(PluginHost::new().expect("PluginHost::new"));
    let handle = host.load(&wasm).await.expect("load dev plugin");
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
        _dir: dir,
        jobs,
        registry,
        exec,
        forward,
        forward_status,
        forward_stop,
        profile_write,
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

/// Seed an `inventory.dev` row through the real cap.
async fn seed_row(rig: &Rig, vps_id: i64, status: &str, workspace: Option<&str>) {
    invoke(
        rig,
        "inventory.dev.set",
        json!({
            "install": {
                "vps_id": vps_id,
                "flavor": "code-server",
                "version": "4.138.0",
                "remote_port": 8080,
                "workspace": workspace,
                "status": status,
                "installed_at": "1700000000",
            }
        }),
    )
    .await
    .unwrap();
}

async fn install_row(rig: &Rig, vps_id: i64) -> Value {
    let out = invoke(rig, "inventory.dev.get", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    out["install"].clone()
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
    assert_eq!(manifest.id, "dev");
    assert_eq!(manifest.abi, 1);

    let names: Vec<&str> = manifest
        .capabilities
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "dev.setup",
            "dev.status",
            "dev.open",
            "dev.close",
            "dev.remote_ssh",
            "dev.uninstall"
        ]
    );

    // Parity with the in-tree registration: every declared name, schema,
    // and flag must equal what `capabilities()` installs natively — the
    // two shells cannot drift because both come from `core::schema`.
    for cap in remotease_app_dev::capabilities() {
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
    // `dev.uninstall` removes software and state: destructive +
    // long-running, gated at `uninstall` like the native UninstallJob's
    // destructive_steps.
    let uninstall = decl("dev.uninstall");
    assert!(uninstall.flags.destructive);
    assert!(uninstall.flags.long_running);
    assert_eq!(
        uninstall.gated_steps.as_deref(),
        Some([core::UNINSTALL_STEP.to_string()].as_slice())
    );
    // `dev.setup` is a durable job but not gated — it installs what the
    // caller asked for and destroys nothing. The rest are plain caps.
    let setup = decl("dev.setup");
    assert!(setup.flags.long_running);
    assert!(!setup.flags.destructive);
    for name in [
        "dev.setup",
        "dev.status",
        "dev.open",
        "dev.close",
        "dev.remote_ssh",
    ] {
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
        "ssh.forward",
        "ssh.forward_status",
        "ssh.forward_stop",
        "inventory.vps.get",
        "inventory.dev.get",
        "inventory.dev.set",
        "inventory.dev.remove",
        "vps.profile.write",
    ];
    expected.sort();
    assert_eq!(required, expected);
}

// ── dev.setup through the guest ──────────────────────────────────────

#[tokio::test]
async fn wasm_dev_setup_runs_the_install_job_through_cap_calls() {
    let Some(rig) = rig(
        vec![
            exec_ok("x86_64\n"),
            exec_ok(
                "remotease-dev: install complete — 127.0.0.1:8080\n\
                 remotease-dev: release-dir=code-server-test-linux-amd64\n",
            ),
            exec_ok("4242\n"),
        ],
        true,
    )
    .await
    else {
        return;
    };

    let out = invoke(
        &rig,
        "dev.setup",
        json!({ "vps_id": rig.vps_id, "workspace": "/srv/app" }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));

    // Not approval-gated: the job runs straight to Done.
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // The in-job invoke drives the same sequence as the native job:
    // probe → uname → base64'd install script → verify.
    let calls = rig.exec.calls();
    assert_eq!(calls.len(), 3, "exec calls: {calls:?}");
    assert_eq!(calls[0], "uname -m");
    let script = decode_script(&calls[1]);
    assert!(
        script.contains(&format!(
            "code-server-{}-linux-amd64.tar.gz",
            core::CODE_SERVER_VERSION
        )),
        "the pinned release reaches the remote script"
    );
    assert!(calls[2].contains("pgrep"), "verify probes the process");

    // The install row the job wrote through `inventory.dev.set`.
    let row = install_row(&rig, rig.vps_id).await;
    assert_eq!(row["flavor"], json!("code-server"));
    assert_eq!(row["version"], json!(core::CODE_SERVER_VERSION));
    assert_eq!(row["remote_port"], json!(8080));
    assert_eq!(row["status"], json!("installed"));
    assert_eq!(row["workspace"], json!("/srv/app"));
}

#[tokio::test]
async fn wasm_dev_setup_unreachable_box_marks_failed_row() {
    let Some(rig) = rig(Vec::new(), false).await else {
        return;
    };
    let out = invoke(&rig, "dev.setup", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { .. } = state else {
        unreachable!()
    };
    assert!(
        rig.exec.calls().is_empty(),
        "an unreachable box must see no exec: {:?}",
        rig.exec.calls()
    );
    let row = install_row(&rig, rig.vps_id).await;
    assert_eq!(row["status"], json!("failed"));
}

// ── dev.status / dev.open / dev.close / dev.remote_ssh ───────────────

#[tokio::test]
async fn wasm_dev_status_reports_row_probe_and_forward() {
    let Some(rig) = rig(vec![exec_ok("4242\n")], true).await else {
        return;
    };
    seed_row(&rig, rig.vps_id, "installed", Some("/srv/app")).await;

    let out = invoke(&rig, "dev.status", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["install"]["status"], json!("installed"));
    assert_eq!(out["running"], json!(true));
    assert_eq!(out["listening"], json!(true));
    assert_eq!(out["forward"]["local_port"], json!(42000));

    // The probe is the generated verify command; the forward lookup is
    // the zero-side-effect read — `ssh.forward` must never run for a
    // status call.
    let calls = rig.exec.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains("pgrep"));
    assert_eq!(rig.forward_status.calls()[0]["remote_port"], json!(8080));
    assert!(
        rig.forward.calls().is_empty(),
        "dev.status must not open or rewrite a forward"
    );
}

#[tokio::test]
async fn wasm_dev_open_returns_the_forward_url() {
    let Some(rig) = rig(Vec::new(), true).await else {
        return;
    };

    // Without an install row, open is invalid_input — and no tunnel
    // may spawn for a box that serves nothing.
    let err = invoke(&rig, "dev.open", json!({ "vps_id": rig.vps_id }))
        .await
        .expect_err("open without an install row must fail");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
    assert!(rig.forward.calls().is_empty());

    seed_row(&rig, rig.vps_id, "installed", None).await;
    let out = invoke(
        &rig,
        "dev.open",
        json!({ "vps_id": rig.vps_id, "workspace": "/srv/app" }),
    )
    .await
    .unwrap();
    assert_eq!(out["local_port"], json!(42000));
    assert_eq!(
        out["url"],
        json!("http://127.0.0.1:42000/?folder=%2Fsrv%2Fapp")
    );

    // The forward request targets the dev app's code-server port.
    let calls = rig.forward.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["vps_id"], json!(rig.vps_id));
    assert_eq!(calls[0]["remote_port"], json!(8080));
}

#[tokio::test]
async fn wasm_dev_close_and_remote_ssh_through_cap_call() {
    let Some(rig) = rig(Vec::new(), true).await else {
        return;
    };

    let out = invoke(&rig, "dev.close", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["stopped"], json!(1));
    let calls = rig.forward_stop.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["vps_id"], json!(rig.vps_id));
    assert_eq!(calls[0]["remote_port"], json!(8080));

    let out = invoke(
        &rig,
        "dev.remote_ssh",
        json!({ "vps_id": rig.vps_id, "workspace": "/srv/app" }),
    )
    .await
    .unwrap();
    assert_eq!(out["alias"], json!("remotease-dev-box"));
    assert_eq!(
        out["url"],
        json!("vscode://vscode-remote/ssh-remote+remotease-dev-box/srv/app")
    );
    assert_eq!(rig.profile_write.calls()[0]["vps_id"], json!(rig.vps_id));
}

// ── dev.uninstall through the guest ──────────────────────────────────

#[tokio::test]
async fn wasm_dev_uninstall_parks_at_uninstall_then_tears_down() {
    let Some(rig) = rig(
        vec![exec_ok(
            "remotease-dev: uninstall complete — removed: unit file, run dir\n",
        )],
        true,
    )
    .await
    else {
        return;
    };
    seed_row(&rig, rig.vps_id, "installed", None).await;

    let out = invoke(&rig, "dev.uninstall", json!({ "vps_id": rig.vps_id }))
        .await
        .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));

    // The job parks at `uninstall` — the approval gate — before any
    // remote `rm` runs.
    let state = wait_for(&rig.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "uninstall".to_string()
        }
    );
    assert!(
        rig.exec.calls().is_empty(),
        "no ssh.exec may run before approval: {:?}",
        rig.exec.calls()
    );
    assert_eq!(
        install_row(&rig, rig.vps_id).await["status"],
        json!("installed"),
        "the install row still stands before approval"
    );

    rig.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // Past the gate: the teardown script ran (base64 transport), the
    // box's forwards were stopped for every port, and the install row
    // is gone.
    let calls = rig.exec.calls();
    assert_eq!(calls.len(), 1, "exec calls: {calls:?}");
    let script = decode_script(&calls[0]);
    assert!(
        script.contains("remotease-dev: uninstall complete"),
        "the generated teardown script ran"
    );
    let stops = rig.forward_stop.calls();
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0]["vps_id"], json!(rig.vps_id));
    assert!(
        stops[0].get("remote_port").is_none(),
        "uninstall stops all of the box's forwards"
    );
    assert!(
        install_row(&rig, rig.vps_id).await.is_null(),
        "the install row is removed after teardown"
    );
}

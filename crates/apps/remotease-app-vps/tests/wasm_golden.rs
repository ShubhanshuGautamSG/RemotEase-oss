//! Task 8 acceptance (wasm golden path): the `vps` app running as a
//! wasm32-wasip1 plugin must produce identical external behavior to the
//! in-tree registration — same capability names, same outputs, same job
//! gating, same files on disk.
//!
//! `src/bin/vps_plugin.rs` is compiled for `wasm32-wasip1` on demand via
//! `cargo build --target wasm32-wasip1`. If the target or bin is absent
//! the tests skip gracefully (eprintln + early return) — the environment
//! blueprint provides the target, so a skip on a provisioned machine is
//! a red flag.
//!
//! The covered path is the spec §7.1 golden path the e2e tests drive:
//! `vps.import` → `vps.harden` (durable job, parked at the `lockout`
//! approval gate) → `vps.profile.write`, plus `vps.list` — all invoked
//! through the *plugin* capability adapters, not the native structs.

use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use remotease_inventory::{Inventory, VpsStatus};
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_plugins::{PlatformServices, PluginCapability, PluginHost};
use remotease_registry::{Actor, Registry};
use remotease_secrets::SecretStore;
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::json;
use tempfile::{TempDir, tempdir};

const ROOT_PASSWORD: &str = "wasm-golden-root-password";

/// Build `vps_plugin` for wasm32-wasip1 and return its .wasm path.
/// `None` (with an eprintln) only when the wasm32-wasip1 target itself is
/// not installed — any other build failure (missing bin, compile error)
/// fails the test: this environment provides the target.
fn build_plugin() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let target_dir = manifest_dir.join("target-wasm");
    let artifact = target_dir
        .join("wasm32-wasip1")
        .join("debug")
        .join("vps_plugin.wasm");

    let output = Command::new(env!("CARGO"))
        .arg("build")
        .arg("--manifest-path")
        .arg(manifest_dir.join("Cargo.toml"))
        .arg("--target")
        .arg("wasm32-wasip1")
        .arg("--bin")
        .arg("vps_plugin")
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
        panic!("vps_plugin wasm build failed:\n{stderr}");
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

/// The same scripted shell the native harden test uses — probes report
/// "not applied" until the mutating command that applies them ran —
/// plus the read-only probe answers the import path expects.
fn shell() -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    |cmd: &str, prior: &[String]| {
        let ran = |pat: &str| prior.iter().any(|c| c.contains(pat));
        let applied = if cmd.starts_with("id ") {
            ran("useradd")
        } else if cmd.contains("grep -qF") || cmd.starts_with("test -s ") {
            ran(">> /home/")
        } else if cmd.contains("ufw --force enable") {
            true
        } else if cmd.starts_with("command -v ufw") || cmd.starts_with("ufw status") {
            ran("ufw --force enable")
        } else if cmd.starts_with("systemctl is-active") {
            ran("enable --now fail2ban")
        } else if cmd.starts_with("dpkg-query") {
            ran("apt-get install -y -qq unattended-upgrades")
        } else {
            true
        };
        // Read-only probes answer with real output regardless of state.
        if cmd == "uname -sm" {
            return (0, "Linux x86_64\n".to_string(), String::new());
        }
        if cmd == "cat /etc/os-release" {
            return (0, "ID=ubuntu\n".to_string(), String::new());
        }
        if cmd == "ss -tln" {
            return (
                0,
                "State Recv-Q Send-Q Local Address:Port\nLISTEN 0 128 0.0.0.0:22\n".to_string(),
                String::new(),
            );
        }
        if applied {
            (0, String::new(), String::new())
        } else {
            (1, String::new(), format!("not applied: {cmd}\n"))
        }
    }
}

struct Rig {
    _dir: TempDir,
    home: TempDir,
    jobs: Jobs,
    registry: Registry,
    inventory: Inventory,
    server: TestServer,
}

/// Full stack: real inventory, secrets, durable runner, wasm host, the
/// platform primitives (with a temp HOME for `sys.*` writes), and the
/// plugin's capability adapters on the registry — the same spine serve()
/// builds when `REMOTEASE_VPS_AS_PLUGIN` swaps registration.
async fn rig() -> Option<Rig> {
    let wasm = plugin_wasm()?;
    let dir = tempdir().unwrap();
    let home = tempdir().unwrap();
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
    let registry = Registry::new(
        inventory.clone(),
        secrets.clone(),
        Arc::new(jobs.detached()),
    );
    jobs.attach_registry(registry.clone());

    remotease_platform_caps::register_with_home(&registry, Some(home.path().to_path_buf()));

    let server = TestServer::start_scripted(ROOT_PASSWORD, true, shell()).await;

    let host = Arc::new(PluginHost::new().expect("PluginHost::new"));
    let handle = host.load(&wasm).await.expect("load vps plugin");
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
        home,
        jobs,
        registry,
        inventory,
        server,
    })
}

async fn wait_for(jobs: &Jobs, id: JobId, pred: impl Fn(&JobState) -> bool) -> JobState {
    for _ in 0..3000 {
        let rec = jobs.get(id).await.unwrap();
        if pred(&rec.state) {
            return rec.state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job {} did not reach expected state", id.0);
}

#[tokio::test]
async fn wasm_golden_path_import_harden_profile() {
    let Some(rig) = rig().await else {
        return;
    };

    // ── vps.import ────────────────────────────────────────────────────
    let out = rig
        .registry
        .invoke(
            Actor::Human,
            "vps.import",
            json!({
                "ip": "127.0.0.1",
                "ssh_port": rig.server.addr.port(),
                "root_password": ROOT_PASSWORD,
                "name": "web-1",
            }),
        )
        .await;
    let out = match out {
        Ok(v) => v,
        Err(e) => panic!(
            "vps.import failed: {e}\nexecuted commands: {:?}",
            rig.server.executed_commands()
        ),
    };

    assert!(!out.to_string().contains(ROOT_PASSWORD));
    assert_eq!(out["probe"]["uname"], json!("Linux x86_64"));
    let vps_id = out["vps"]["id"].as_i64().expect("vps id in output");
    let row = rig.inventory.get_vps(vps_id).await.unwrap();
    assert_eq!(row.ssh_user, "root");
    assert_eq!(row.status, VpsStatus::Reachable);
    let pref = row.password_ref.expect("password_ref set");
    assert!(pref.0.starts_with("password:"), "opaque ref: {}", pref.0);
    assert_eq!(
        row.host_key_fp.as_deref(),
        Some(rig.server.host_key_fp.as_str())
    );
    assert!(
        rig.server
            .executed_commands()
            .iter()
            .any(|c| c == "uname -sm"),
        "import must probe via ssh: {:?}",
        rig.server.executed_commands()
    );

    // ── vps.harden ────────────────────────────────────────────────────
    let out = rig
        .registry
        .invoke(Actor::Human, "vps.harden", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id in output"));

    let state = wait_for(&rig.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "lockout".to_string()
        }
    );

    let executed = rig.server.executed_commands();
    let probe_at = executed
        .iter()
        .position(|c| c == "true")
        .expect("verify_new_login probe ran before the gate");
    assert!(executed.iter().any(|c| c.starts_with("useradd")));
    assert!(
        executed[..probe_at]
            .iter()
            .all(|c| !c.contains("sshd_config.d")),
        "no lockout command may run before approval: {executed:?}"
    );

    rig.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let executed = rig.server.executed_commands();
    let lockout_at = executed
        .iter()
        .position(|c| c.contains("sshd_config.d"))
        .expect("lockout command ran after approval");
    assert!(probe_at < lockout_at, "verify must precede lockout");

    let vps = rig.inventory.get_vps(vps_id).await.unwrap();
    assert_eq!(vps.ssh_user, "deploy");
    let key_ref = vps.key_ref.expect("new key ref recorded");
    assert!(key_ref.0.starts_with("ssh_key:"));
    assert_eq!(vps.status, VpsStatus::Hardened);

    let result = rig.jobs.result(job_id).await.unwrap().unwrap();
    assert_eq!(result["hardened"], json!(true));
    assert!(result["key_ref"].as_str().unwrap().starts_with("ssh_key:"));
    let steps_run = result["steps_run"].as_array().expect("steps_run");
    assert!(
        steps_run.iter().any(|s| s == "lockout"),
        "lockout ran post-approval: {result}"
    );

    // ── vps.list ──────────────────────────────────────────────────────
    let out = rig
        .registry
        .invoke(Actor::Human, "vps.list", json!({}))
        .await
        .unwrap();
    let rows = out["vps"].as_array().expect("vps array");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(vps_id));
    assert_eq!(rows[0]["name"], json!("web-1"));
    assert_eq!(rows[0]["status"], json!("hardened"));

    // ── vps.profile.write ─────────────────────────────────────────────
    let out = rig
        .registry
        .invoke(
            Actor::Human,
            "vps.profile.write",
            json!({ "vps_id": vps_id }),
        )
        .await
        .unwrap();
    assert_eq!(out["host"], json!("remotease-web-1"));

    let conf = rig.home.path().join(".ssh/config.d/remotease-web-1");
    let body = std::fs::read_to_string(&conf).unwrap();
    assert!(body.contains("Host remotease-web-1\n"), "fragment: {body}");
    assert!(body.contains("HostName 127.0.0.1\n"), "fragment: {body}");
    assert!(body.contains("User deploy\n"), "fragment: {body}");
    assert!(body.contains("IdentityFile ~/.remotease/keys/remotease-web-1\n"));

    let key_path = rig.home.path().join(".remotease/keys/remotease-web-1");
    assert_eq!(out["key_path"], json!(key_path.display().to_string()));
    let pem = std::fs::read_to_string(&key_path).unwrap();
    assert!(pem.contains("PRIVATE KEY"), "materialized key file");
}

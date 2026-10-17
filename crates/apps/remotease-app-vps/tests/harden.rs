//! Task 9 acceptance (job): `vps.harden` driven against the Task-5
//! in-process SSH server with a scripted shell state.
//!
//! - dry_run renders the command list and executes nothing.
//! - a real run pauses at `AwaitingApproval{step:"lockout"}` and finishes
//!   only after approval, with the row flipped to the deploy+key identity.
//! - a `verify_new_login` failure aborts before the lockout step runs and
//!   restores the previous access path — the box stays reachable as root.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use remotease_app_vps::HardenCapability;
use remotease_inventory::{Inventory, NewVps, VpsStatus};
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_registry::{Actor, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const ROOT_PASSWORD: &str = "root-password";

/// Scripted shell: probes (check/verify) report "not applied" until the
/// mutating command that applies them has run; every `run` succeeds. The
/// `prior` log is the fake box's state.
fn shell() -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    |cmd: &str, prior: &[String]| {
        let ran = |pat: &str| prior.iter().any(|c| c.contains(pat));
        let applied = if cmd.starts_with("id ") {
            ran("useradd")
        } else if cmd.contains("grep -qF") || cmd.starts_with("test -s ") {
            ran(">> /home/")
        } else if cmd.contains("ufw --force enable") {
            // The mutating ufw run — it also starts with `command -v ufw`,
            // so it must be classified before the probes below.
            true
        } else if cmd.starts_with("command -v ufw") || cmd.starts_with("ufw status") {
            ran("ufw --force enable")
        } else if cmd.starts_with("systemctl is-active") {
            ran("enable --now fail2ban")
        } else if cmd.starts_with("dpkg-query") {
            ran("apt-get install -y -qq unattended-upgrades")
        } else {
            // `true` (verify_probe) and every mutating `run` command.
            true
        };
        if applied {
            (0, String::new(), String::new())
        } else {
            (1, String::new(), format!("not applied: {cmd}\n"))
        }
    }
}

struct Harness {
    _dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    inventory: Inventory,
    server: TestServer,
    vps_id: i64,
}

async fn harness(accept_any_pubkey: bool) -> Harness {
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = SecretStore::open(
        &dir.path().join("secrets"),
        &SecretString::from("pw".to_owned()),
    )
    .unwrap();
    let password_ref = secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let secrets = Arc::new(secrets);

    let server = TestServer::start_scripted(ROOT_PASSWORD, accept_any_pubkey, shell()).await;

    let vps_id = inventory
        .add_vps(NewVps {
            name: "test-box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: server.addr.port(),
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        dir.path().join("job-logs"),
    );
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    // The capability's platform access rides the Task-5 primitives now.
    remotease_platform_caps::register_with_home(&registry, None);
    registry.register(Arc::new(HardenCapability));

    Harness {
        _dir: dir,
        jobs,
        registry,
        inventory,
        server,
        vps_id,
    }
}

async fn invoke(h: &Harness, input: Value) -> JobId {
    let out = h
        .registry
        .invoke(Actor::Human, "vps.harden", input)
        .await
        .unwrap();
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

#[tokio::test]
async fn refuses_a_box_that_does_not_sign_in_as_root() {
    let h = harness(true).await;
    h.registry
        .invoke(
            Actor::Human,
            "inventory.vps.set_credentials",
            json!({ "id": h.vps_id, "ssh_user": "ubuntu", "key_ref": null }),
        )
        .await
        .unwrap();

    let err = h
        .registry
        .invoke(
            Actor::Human,
            "vps.harden",
            json!({ "vps_id": h.vps_id, "dry_run": true }),
        )
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("signs in as `ubuntu`") && msg.contains("not root"),
        "{msg}"
    );
    // Nothing was submitted and nothing ran on the box.
    assert!(h.jobs.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn dry_run_returns_commands_and_executes_nothing() {
    let h = harness(true).await;
    let id = invoke(&h, json!({ "vps_id": h.vps_id, "dry_run": true })).await;

    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let result = h.jobs.result(id).await.unwrap().expect("job result");
    assert_eq!(result["dry_run"], json!(true));
    let steps = result["steps"].as_array().expect("rendered steps");
    assert_eq!(steps.len(), 7);
    assert!(
        steps
            .iter()
            .any(|s| s["name"] == "lockout" && s["destructive"] == true)
    );
    assert!(
        steps
            .iter()
            .any(|s| s["name"] == "create_user" && s["run"].as_str().unwrap().contains("useradd"))
    );

    // Not a single command reached the fake box.
    assert!(
        h.server.executed_commands().is_empty(),
        "dry run must not exec: {:?}",
        h.server.executed_commands()
    );
}

#[tokio::test]
async fn real_run_pauses_at_lockout_then_hardens() {
    let h = harness(true).await;
    let id = invoke(&h, json!({ "vps_id": h.vps_id })).await;

    // The job parks on the destructive lockout step only.
    let state = wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "lockout".to_string()
        }
    );

    // Everything before the gate already ran — including the second
    // connection's `true` probe against the new credentials.
    let executed = h.server.executed_commands();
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

    h.jobs.approve(id).await.unwrap();
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let executed = h.server.executed_commands();
    let lockout_at = executed
        .iter()
        .position(|c| c.contains("sshd_config.d"))
        .expect("lockout command ran after approval");
    assert!(
        probe_at < lockout_at,
        "verify must precede lockout: {executed:?}"
    );

    // The row now points at the new access path: deploy user + key ref.
    let vps = h.inventory.get_vps(h.vps_id).await.unwrap();
    assert_eq!(vps.ssh_user, "deploy");
    assert!(vps.key_ref.is_some(), "new key ref recorded");
    assert_eq!(vps.status, VpsStatus::Hardened);

    let result = h.jobs.result(id).await.unwrap().unwrap();
    assert_eq!(result["hardened"], json!(true));
    assert!(result["key_ref"].as_str().unwrap().starts_with("ssh_key:"));
}

#[tokio::test]
async fn verify_new_login_failure_aborts_before_lockout() {
    // This box never accepts the new key — the same shape as install_pubkey
    // having silently failed: verify_probe cannot authenticate.
    let h = harness(false).await;
    let id = invoke(&h, json!({ "vps_id": h.vps_id })).await;

    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(
        error.contains("still reachable as root"),
        "failure must report the box was not stranded: {error}"
    );

    let executed = h.server.executed_commands();
    assert!(
        !executed.iter().any(|c| c.contains("sshd_config.d")),
        "lockout must never run after a failed verify: {executed:?}"
    );
    assert!(
        !executed.iter().any(|c| c == "true"),
        "the probe itself failed, so `true` was never exec'd: {executed:?}"
    );

    // Access path restored: the box is left exactly as it was — root login.
    let vps = h.inventory.get_vps(h.vps_id).await.unwrap();
    assert_eq!(vps.ssh_user, "root");
    assert!(vps.key_ref.is_none());
}

//! Task 8 acceptance (job): `util.gh_runner.remove` driven against the
//! Task-5 in-process SSH server with a scripted shell state.
//!
//! - a real run pauses at `AwaitingApproval{step:"deregister_and_remove"}`
//!   (the whole recipe is one destructive step) and finishes only after
//!   approval, deleting the runner record from `ctx.inventory.kv(KV_SCOPE)`.
//! - removing an unknown runner name fails fast (`NotFound`) without
//!   submitting a job.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use remotease_app_utilities::core;
use remotease_app_utilities::{RemoveCapability, SetupCapability, StatusCapability};
use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_registry::{Actor, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::json;
use tempfile::{TempDir, tempdir};

const ROOT_PASSWORD: &str = "root-password";

/// Scripted shell for the remove recipe: `deregister_and_remove` is one
/// compound command with no check/verify to fake, so every run succeeds.
fn remove_shell() -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    |_cmd: &str, _prior: &[String]| (0, String::new(), String::new())
}

struct Harness {
    _dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    inventory: Inventory,
    server: TestServer,
    vps_id: i64,
}

type BoxedShell = Box<dyn Fn(&str, &[String]) -> (u32, String, String) + Send + Sync>;

async fn harness(script: BoxedShell) -> Harness {
    harness_with_user("root", script).await
}

async fn harness_with_user(ssh_user: &str, script: BoxedShell) -> Harness {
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

    let server = TestServer::start_scripted(ROOT_PASSWORD, true, script).await;

    let vps_id = inventory
        .add_vps(NewVps {
            name: "test-box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: server.addr.port(),
            ssh_user: ssh_user.to_string(),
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
    remotease_platform_caps::register_with_home(&registry, None);
    registry.register(Arc::new(SetupCapability));
    registry.register(Arc::new(StatusCapability));
    registry.register(Arc::new(RemoveCapability));

    Harness {
        _dir: dir,
        jobs,
        registry,
        inventory,
        server,
        vps_id,
    }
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
async fn remove_requires_approval_then_deletes_the_record() {
    // Seed a GhRunnerRecord directly (simulating a prior successful setup)
    // rather than running the full setup job — this test is scoped to
    // remove's own behavior.
    let h = harness(Box::new(remove_shell())).await;
    let record = core::GhRunnerRecord {
        vps_id: h.vps_id,
        name: "default".into(),
        repo_url: "https://github.com/acme/widgets".into(),
        labels: "self-hosted".into(),
        runner_version: "2.338.1".into(),
        work_dir: "/opt/gh-runner/default".into(),
        service_name: "actions.runner.default".into(),
        installed_at: 0,
        status: "installed".into(),
    };
    h.inventory
        .kv(core::KV_SCOPE)
        .set(&core::kv_key(h.vps_id, "default"), &record)
        .await
        .unwrap();

    let out = h
        .registry
        .invoke(
            Actor::Human,
            "util.gh_runner.remove",
            json!({ "vps_id": h.vps_id, "name": "default", "token": "ghs_removal_marker" }),
        )
        .await
        .unwrap();
    let id = JobId(out["job_id"].as_i64().unwrap());

    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(id).await.unwrap();
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let gone: Option<core::GhRunnerRecord> = h
        .inventory
        .kv(core::KV_SCOPE)
        .get(&core::kv_key(h.vps_id, "default"))
        .await
        .unwrap();
    assert!(gone.is_none(), "record must be deleted after remove");

    let executed = h.server.executed_commands();
    assert!(
        executed
            .iter()
            .any(|c| c.contains("config.sh remove --token 'ghs_removal_marker'"))
    );
}

#[tokio::test]
async fn remove_dry_run_previews_steps_without_touching_the_box_or_deleting_the_record() {
    let h = harness(Box::new(remove_shell())).await;
    let record = core::GhRunnerRecord {
        vps_id: h.vps_id,
        name: "default".into(),
        repo_url: "https://github.com/acme/widgets".into(),
        labels: "self-hosted".into(),
        runner_version: "2.338.1".into(),
        work_dir: "/opt/gh-runner/default".into(),
        service_name: "actions.runner.default".into(),
        installed_at: 0,
        status: "installed".into(),
    };
    h.inventory
        .kv(core::KV_SCOPE)
        .set(&core::kv_key(h.vps_id, "default"), &record)
        .await
        .unwrap();

    let out = h
        .registry
        .invoke(
            Actor::Human,
            "util.gh_runner.remove",
            json!({
                "vps_id": h.vps_id,
                "name": "default",
                "token": "ghs_removal_marker",
                "dry_run": true
            }),
        )
        .await
        .unwrap();
    let id = JobId(out["job_id"].as_i64().unwrap());

    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let result = h.jobs.result(id).await.unwrap().unwrap();
    assert_eq!(result["dry_run"], json!(true));
    assert!(
        result["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "deregister_and_remove"),
        "expected a deregister_and_remove step in the preview: {result}"
    );
    assert!(
        h.server.executed_commands().is_empty(),
        "dry run must not exec anything"
    );

    let still_there: Option<core::GhRunnerRecord> = h
        .inventory
        .kv(core::KV_SCOPE)
        .get(&core::kv_key(h.vps_id, "default"))
        .await
        .unwrap();
    assert!(still_there.is_some(), "dry run must not delete the record");
}

#[tokio::test]
async fn remove_stops_and_uninstalls_the_service_before_deregistering() {
    // The GH runner refuses `config.sh remove` while its service is still
    // installed — `svc.sh stop`/`uninstall` must run first.
    let h = harness(Box::new(remove_shell())).await;
    let record = core::GhRunnerRecord {
        vps_id: h.vps_id,
        name: "default".into(),
        repo_url: "https://github.com/acme/widgets".into(),
        labels: "self-hosted".into(),
        runner_version: "2.338.1".into(),
        work_dir: "/opt/gh-runner/default".into(),
        service_name: "actions.runner.default".into(),
        installed_at: 0,
        status: "installed".into(),
    };
    h.inventory
        .kv(core::KV_SCOPE)
        .set(&core::kv_key(h.vps_id, "default"), &record)
        .await
        .unwrap();

    let out = h
        .registry
        .invoke(
            Actor::Human,
            "util.gh_runner.remove",
            json!({ "vps_id": h.vps_id, "name": "default", "token": "ghs_removal_marker" }),
        )
        .await
        .unwrap();
    let id = JobId(out["job_id"].as_i64().unwrap());
    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(id).await.unwrap();
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;

    let executed = h.server.executed_commands();
    let cmd = executed
        .iter()
        .find(|c| c.contains("config.sh remove"))
        .expect("deregister command executed");
    let stop_pos = cmd.find("svc.sh stop").expect("svc.sh stop present");
    let uninstall_pos = cmd
        .find("svc.sh uninstall")
        .expect("svc.sh uninstall present");
    let remove_pos = cmd
        .find("config.sh remove")
        .expect("config.sh remove present");
    assert!(
        stop_pos < uninstall_pos && uninstall_pos < remove_pos,
        "service must be stopped+uninstalled before config.sh remove: {cmd}"
    );
}

/// The same fake box, for a non-root login: `sudo -n true` succeeds only
/// when `sudo_ok`, and `sudo -n sh -c '<cmd>'` runs `<cmd>` (only when
/// `sudo_ok`; otherwise the box answers like a sudo that wants a password).
fn sudo_remove_shell(
    sudo_ok: bool,
) -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    move |cmd: &str, _prior: &[String]| {
        if cmd == "sudo -n true" {
            return if sudo_ok {
                (0, String::new(), String::new())
            } else {
                (
                    1,
                    String::new(),
                    "sudo: a password is required\n".to_string(),
                )
            };
        }
        if cmd.starts_with("sudo -n sh -c '") {
            return (0, String::new(), String::new());
        }
        (126, String::new(), format!("permission denied: {cmd}\n"))
    }
}

async fn non_root_harness(sudo_ok: bool) -> Harness {
    harness_with_user("deploy", Box::new(sudo_remove_shell(sudo_ok))).await
}

#[tokio::test]
async fn remove_elevates_through_sudo_on_a_non_root_box() {
    let h = non_root_harness(true).await;
    let record = core::GhRunnerRecord {
        vps_id: h.vps_id,
        name: "default".into(),
        repo_url: "https://github.com/acme/widgets".into(),
        labels: "self-hosted".into(),
        runner_version: "2.338.1".into(),
        work_dir: "/opt/gh-runner/default".into(),
        service_name: "actions.runner.default".into(),
        installed_at: 0,
        status: "installed".into(),
    };
    h.inventory
        .kv(core::KV_SCOPE)
        .set(&core::kv_key(h.vps_id, "default"), &record)
        .await
        .unwrap();

    let out = h
        .registry
        .invoke(
            Actor::Human,
            "util.gh_runner.remove",
            json!({ "vps_id": h.vps_id, "name": "default", "token": "ghs_removal_marker" }),
        )
        .await
        .unwrap();
    let id = JobId(out["job_id"].as_i64().unwrap());
    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(id).await.unwrap();
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let executed = h.server.executed_commands();
    for c in executed.iter().filter(|c| c.as_str() != "sudo -n true") {
        assert!(c.starts_with("sudo -n sh -c '"), "un-elevated command: {c}");
    }
}

#[tokio::test]
async fn remove_fails_clearly_without_passwordless_sudo() {
    let h = non_root_harness(false).await;
    let record = core::GhRunnerRecord {
        vps_id: h.vps_id,
        name: "default".into(),
        repo_url: "https://github.com/acme/widgets".into(),
        labels: "self-hosted".into(),
        runner_version: "2.338.1".into(),
        work_dir: "/opt/gh-runner/default".into(),
        service_name: "actions.runner.default".into(),
        installed_at: 0,
        status: "installed".into(),
    };
    h.inventory
        .kv(core::KV_SCOPE)
        .set(&core::kv_key(h.vps_id, "default"), &record)
        .await
        .unwrap();

    let out = h
        .registry
        .invoke(
            Actor::Human,
            "util.gh_runner.remove",
            json!({ "vps_id": h.vps_id, "name": "default", "token": "ghs_removal_marker" }),
        )
        .await
        .unwrap();
    let id = JobId(out["job_id"].as_i64().unwrap());
    // The sudo probe runs before the approval checkpoint, so a box without
    // passwordless sudo fails immediately — it never reaches AwaitingApproval.
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(
        error.contains("signs in as `deploy`") && error.contains("passwordless sudo"),
        "{error}"
    );
}

#[tokio::test]
async fn remove_on_an_unknown_runner_name_fails_fast_without_submitting_a_job() {
    let h = harness(Box::new(remove_shell())).await;
    let err = h
        .registry
        .invoke(
            Actor::Human,
            "util.gh_runner.remove",
            json!({ "vps_id": h.vps_id, "name": "nope", "token": "t" }),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        remotease_registry::CapabilityError::NotFound(_)
    ));
}

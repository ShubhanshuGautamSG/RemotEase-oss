//! Task 6 acceptance (job): `util.gh_runner.setup` driven against the
//! Task-5 in-process SSH server with a scripted shell state.
//!
//! - a real run pauses at `AwaitingApproval{step:"register_and_start"}` and
//!   finishes only after approval, with the runner record persisted to
//!   `ctx.inventory.kv(KV_SCOPE)`.
//! - the registration token reaches the box's real `ssh.exec` call but
//!   never appears in the job log or the audit table.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use remotease_app_utilities::SetupCapability;
use remotease_app_utilities::core;
use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_registry::{Actor, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const ROOT_PASSWORD: &str = "root-password";

/// Scripted shell for the setup recipe: every `run` succeeds; each
/// `check`/`verify` reports "applied" only after its mutating `run` has
/// executed.
fn setup_shell() -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    |cmd: &str, prior: &[String]| {
        let ran = |pat: &str| prior.iter().any(|c| c.contains(pat));
        if cmd == "uname -m" {
            return (0, "x86_64\n".to_string(), String::new());
        }
        if cmd.starts_with("cat ") && cmd.ends_with("/.service") {
            return (
                0,
                "actions.runner.acme-widgets.default.service\n".to_string(),
                String::new(),
            );
        }
        let applied = if cmd.starts_with("id ") {
            ran("useradd")
        } else if cmd.starts_with("test -x") && cmd.contains("config.sh") {
            ran("tar xzf")
        } else if cmd.starts_with("test -f") && cmd.contains(".runner") {
            ran("config.sh --url")
        } else if cmd.contains("svc.sh status") {
            ran("svc.sh install")
        } else if (cmd.starts_with("test -f") && cmd.contains("cleanup"))
            || cmd.starts_with("systemctl is-enabled")
        {
            ran("enable --now")
        } else {
            // uname handled above; every mutating run succeeds.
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

type BoxedShell = Box<dyn Fn(&str, &[String]) -> (u32, String, String) + Send + Sync>;

async fn harness() -> Harness {
    harness_with(Box::new(setup_shell())).await
}

async fn harness_with(script: BoxedShell) -> Harness {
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
        .invoke(Actor::Human, "util.gh_runner.setup", input)
        .await
        .unwrap();
    JobId(out["job_id"].as_i64().expect("job_id in output"))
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
async fn setup_pauses_for_approval_then_installs_and_records() {
    let h = harness().await;
    let id = invoke(
        &h,
        json!({
            "vps_id": h.vps_id,
            "repo_url": "https://github.com/acme/widgets",
            "token": "ghs_approval_marker"
        }),
    )
    .await;

    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(id).await.unwrap();
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // The record was written to the util_gh_runner scope.
    let rec: Option<core::GhRunnerRecord> = h
        .inventory
        .kv(core::KV_SCOPE)
        .get(&core::kv_key(h.vps_id, "default"))
        .await
        .unwrap();
    let rec = rec.expect("runner record persisted");
    assert_eq!(rec.status, "installed");
    assert_eq!(rec.runner_version, "2.338.1");
    // The real unit name `svc.sh install` generated (read back from the
    // box's `.service` file) — not a guessed `actions.runner.<name>`.
    assert_eq!(rec.service_name, "actions.runner.acme-widgets.default");
}

/// The same fake box, for a non-root login: `sudo -n true` succeeds only
/// when `sudo_ok`, and `sudo -n sh -c '<cmd>'` runs `<cmd>` (only when
/// `sudo_ok`; otherwise the box answers like a sudo that wants a password).
fn sudo_setup_shell(
    sudo_ok: bool,
) -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    let inner = setup_shell();
    move |cmd: &str, prior: &[String]| {
        if cmd == "uname -m" {
            return (0, "x86_64\n".to_string(), String::new());
        }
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
        if let Some(rest) = cmd.strip_prefix("sudo -n sh -c '") {
            let body = rest.strip_suffix('\'').unwrap().replace("'\\''", "'");
            let unwrapped: Vec<String> = prior
                .iter()
                .map(|c| {
                    c.strip_prefix("sudo -n sh -c '")
                        .and_then(|r| r.strip_suffix('\''))
                        .map(|b| b.replace("'\\''", "'"))
                        .unwrap_or_else(|| c.clone())
                })
                .collect();
            return inner(&body, &unwrapped);
        }
        // A bare (un-sudo'd) recipe command on a non-root box must not
        // happen: it would fail for real.
        (126, String::new(), format!("permission denied: {cmd}\n"))
    }
}

async fn non_root_harness(sudo_ok: bool) -> Harness {
    harness_with_user("deploy", Box::new(sudo_setup_shell(sudo_ok))).await
}

#[tokio::test]
async fn setup_elevates_through_sudo_on_a_non_root_box() {
    let h = non_root_harness(true).await;
    let id = invoke(
        &h,
        json!({
            "vps_id": h.vps_id,
            "repo_url": "https://github.com/acme/widgets",
            "token": "ghs_x"
        }),
    )
    .await;
    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(id).await.unwrap();
    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let executed = h.server.executed_commands();
    for c in executed
        .iter()
        .filter(|c| !matches!(c.as_str(), "sudo -n true" | "uname -m"))
    {
        assert!(c.starts_with("sudo -n sh -c '"), "un-elevated command: {c}");
    }
}

#[tokio::test]
async fn setup_fails_clearly_without_passwordless_sudo() {
    let h = non_root_harness(false).await;
    let id = invoke(
        &h,
        json!({
            "vps_id": h.vps_id,
            "repo_url": "https://github.com/acme/widgets",
            "token": "ghs_x"
        }),
    )
    .await;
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
async fn setup_rejects_reusing_a_name_already_registered_to_a_different_repo() {
    let h = harness().await;
    let existing = core::GhRunnerRecord {
        vps_id: h.vps_id,
        name: "default".into(),
        repo_url: "https://github.com/acme/old".into(),
        labels: "self-hosted".into(),
        runner_version: "2.338.1".into(),
        work_dir: "/opt/gh-runner/default".into(),
        service_name: "actions.runner.acme-old.default".into(),
        installed_at: 0,
        status: "installed".into(),
    };
    h.inventory
        .kv(core::KV_SCOPE)
        .set(&core::kv_key(h.vps_id, "default"), &existing)
        .await
        .unwrap();

    let err = h
        .registry
        .invoke(
            Actor::Human,
            "util.gh_runner.setup",
            json!({
                "vps_id": h.vps_id,
                "repo_url": "https://github.com/acme/new",
                "token": "ghs_x"
            }),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        remotease_registry::CapabilityError::InvalidInput(_)
    ));
}

#[tokio::test]
async fn the_raw_token_never_leaks_into_logs_or_audit_but_reaches_ssh_exec() {
    let h = harness().await;
    const TOKEN: &str = "ghs_TOKENMARKER_must_never_leak_1234567890";
    let id = invoke(
        &h,
        json!({
            "vps_id": h.vps_id,
            "repo_url": "https://github.com/acme/widgets",
            "token": TOKEN
        }),
    )
    .await;
    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(id).await.unwrap();
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;

    // 1) The box DID receive the real token on the configure exec.
    let executed = h.server.executed_commands();
    let configure = executed
        .iter()
        .find(|c| c.contains("config.sh --url"))
        .expect("configure step executed");
    assert!(
        configure.contains(TOKEN),
        "configure exec must carry the real token"
    );

    // 2) No job-log line contains the token.
    let logs = h.jobs.read_log(id).await.unwrap();
    for line in &logs {
        assert!(!line.contains(TOKEN), "token leaked into job log: {line}");
    }
    // And a log line for configure exists and shows the redaction.
    assert!(
        logs.iter()
            .any(|l| l.contains("configure") && l.contains("***")),
        "configure should be logged with a redacted token: {logs:?}"
    );

    // 3) The audit table never carries the token (it stores only input_hash).
    let audit = h
        .registry
        .invoke(Actor::Human, "audit.list", json!({}))
        .await
        .unwrap();
    assert!(
        !audit.to_string().contains(TOKEN),
        "token leaked into audit"
    );
}

#[tokio::test]
async fn setup_dry_run_previews_steps_without_touching_the_box() {
    let h = harness().await;
    let id = invoke(
        &h,
        json!({
            "vps_id": h.vps_id,
            "repo_url": "https://github.com/acme/widgets",
            "token": "ghs_x",
            "dry_run": true
        }),
    )
    .await;

    let state = wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    let result = h.jobs.result(id).await.unwrap().unwrap();
    assert_eq!(result["dry_run"], json!(true));
    assert!(
        result["steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "configure"),
        "expected a configure step in the preview: {result}"
    );
    assert!(
        h.server.executed_commands().is_empty(),
        "dry run must not exec anything"
    );
}

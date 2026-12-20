//! `util.github.*` against the in-process SSH server with a scripted box:
//! the approval gate, the token reaching only stdin, the optional identity
//! step, dry run, input checks, and the status probe.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use remotease_app_utilities::{
    GithubLogoutCapability, GithubSetupCapability, GithubStatusCapability,
};
use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_registry::{Actor, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const ROOT_PASSWORD: &str = "root-password";
const TOKEN: &str = "github_pat_TOKEN_MARKER";

/// A box where each `check`/`verify` passes only after its step's `run`.
fn github_shell(uname: &'static str) -> BoxedShell {
    Box::new(move |cmd: &str, prior: &[String]| {
        let ran = |pat: &str| prior.iter().any(|c| c.contains(pat));
        if cmd == "uname -sm" {
            return (0, format!("{uname}\n"), String::new());
        }
        let ok = if cmd.contains("command -v gh") || cmd.contains("gh --version") {
            ran("curl -fsSL")
        } else if cmd.contains("gh auth status") {
            ran("--with-token")
        } else if cmd.contains("--get-all credential") {
            ran("gh auth setup-git")
        } else if cmd.starts_with("test ") {
            ran("git config --global user.name")
        } else {
            true
        };
        (u32::from(!ok), String::new(), String::new())
    })
}

struct Harness {
    _dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    server: TestServer,
    vps_id: i64,
}

type BoxedShell = Box<dyn Fn(&str, &[String]) -> (u32, String, String) + Send + Sync>;

async fn harness_with(script: BoxedShell) -> Harness {
    let ssh_user = "root";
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
    registry.register(Arc::new(GithubSetupCapability));
    registry.register(Arc::new(GithubStatusCapability));
    registry.register(Arc::new(GithubLogoutCapability));

    Harness {
        _dir: dir,
        jobs,
        registry,
        server,
        vps_id,
    }
}

async fn invoke(h: &Harness, input: Value) -> JobId {
    let out = h
        .registry
        .invoke(Actor::Human, "util.github.setup", input)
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

async fn run_to_done(h: &Harness, input: Value) {
    let id = invoke(h, input).await;
    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(id).await.unwrap();
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;
}

#[tokio::test]
async fn nothing_signs_in_before_approval() {
    let h = harness_with(github_shell("Linux x86_64")).await;
    let id = invoke(&h, json!({ "vps_id": h.vps_id, "token": TOKEN })).await;

    let state = wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;

    assert!(matches!(state, JobState::AwaitingApproval { step } if step == "login"));
    assert!(h.server.received_stdin().is_empty());
    assert!(
        !h.server
            .executed_commands()
            .iter()
            .any(|c| c.contains("gh auth login"))
    );
}

#[tokio::test]
async fn token_goes_to_stdin_only_and_identity_is_skipped_when_absent() {
    let h = harness_with(github_shell("Linux x86_64")).await;
    run_to_done(&h, json!({ "vps_id": h.vps_id, "token": TOKEN })).await;

    assert_eq!(h.server.received_stdin(), vec![format!("{TOKEN}\n")]);
    let commands = h.server.executed_commands().join("\n");
    assert!(!commands.contains(TOKEN), "token on a command line");
    assert!(commands.contains("linux_amd64.tar.gz"));
    assert!(commands.contains("sha256sum -c -"));
    assert!(commands.contains("gh auth setup-git"));
    assert!(!commands.contains("user.name"));
    let audit = h
        .registry
        .invoke(Actor::Human, "audit.list", json!({}))
        .await
        .unwrap();
    assert!(!audit.to_string().contains(TOKEN), "token in audit");
}

#[tokio::test]
async fn token_never_reaches_the_job_log() {
    let h = harness_with(github_shell("Linux x86_64")).await;
    let id = invoke(&h, json!({ "vps_id": h.vps_id, "token": TOKEN })).await;
    wait_for(&h.jobs, id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    h.jobs.approve(id).await.unwrap();
    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;

    let logs = h.jobs.read_log(id).await.unwrap();
    assert!(logs.iter().any(|l| l.contains("gh auth login")), "{logs:?}");
    assert!(logs.iter().all(|l| !l.contains(TOKEN)), "{logs:?}");
}

#[tokio::test]
async fn identity_is_set_shell_quoted_on_an_arm_box() {
    let h = harness_with(github_shell("Linux aarch64")).await;
    run_to_done(
        &h,
        json!({
            "vps_id": h.vps_id,
            "token": TOKEN,
            "git_name": "O'Brien; reboot",
            "git_email": "dev@example.com"
        }),
    )
    .await;

    let commands = h.server.executed_commands().join("\n");
    assert!(commands.contains("linux_arm64.tar.gz"));
    assert!(commands.contains(r"git config --global user.name 'O'\''Brien; reboot'"));
}

#[tokio::test]
async fn unsupported_box_fails_without_installing() {
    let h = harness_with(github_shell("Darwin arm64")).await;
    let id = invoke(&h, json!({ "vps_id": h.vps_id, "token": TOKEN })).await;

    wait_for(&h.jobs, id, |s| matches!(s, JobState::Failed { .. })).await;

    assert_eq!(h.server.executed_commands(), vec!["uname -sm".to_string()]);
}

#[tokio::test]
async fn dry_run_touches_nothing() {
    let h = harness_with(github_shell("Linux x86_64")).await;
    let id = invoke(
        &h,
        json!({ "vps_id": h.vps_id, "token": TOKEN, "dry_run": true }),
    )
    .await;

    wait_for(&h.jobs, id, |s| matches!(s, JobState::Done)).await;

    assert!(h.server.executed_commands().is_empty());
}

#[tokio::test]
async fn bad_input_is_rejected() {
    let h = harness_with(github_shell("Linux x86_64")).await;
    for input in [
        json!({ "vps_id": h.vps_id, "token": "  " }),
        json!({ "vps_id": h.vps_id, "token": "two tokens" }),
        json!({ "vps_id": h.vps_id, "token": TOKEN, "git_name": "Only Name" }),
        json!({ "vps_id": h.vps_id, "token": TOKEN, "git_name": "a\nb", "git_email": "a@b.c" }),
        json!({ "vps_id": 9999, "token": TOKEN }),
    ] {
        let result = h
            .registry
            .invoke(Actor::Human, "util.github.setup", input.clone())
            .await;
        assert!(result.is_err(), "accepted {input}");
    }
    assert!(h.server.executed_commands().is_empty());
}

#[tokio::test]
async fn status_reports_what_the_probe_printed() {
    for (stdout, expected) in [
        (
            "",
            json!({"gh_installed": false, "authenticated": false, "account": null, "git_configured": false}),
        ),
        (
            "gh=1\nauth=1\naccount=octocat\nhelper=1\n",
            json!({"gh_installed": true, "authenticated": true, "account": "octocat", "git_configured": true}),
        ),
    ] {
        let h = harness_with(Box::new(move |_: &str, _: &[String]| {
            (0, stdout.to_string(), String::new())
        }))
        .await;
        let out = h
            .registry
            .invoke(
                Actor::Human,
                "util.github.status",
                json!({ "vps_id": h.vps_id }),
            )
            .await
            .unwrap();
        assert_eq!(out, expected);
    }
}

#[tokio::test]
async fn logout_is_human_only_and_runs_gh_auth_logout() {
    let h = harness_with(Box::new(|_: &str, _: &[String]| {
        (0, String::new(), String::new())
    }))
    .await;
    let denied = h
        .registry
        .invoke(
            Actor::Agent("s1".into()),
            "util.github.logout",
            json!({ "vps_id": h.vps_id }),
        )
        .await;
    assert!(denied.is_err(), "an agent must not sign a box out");
    assert!(h.server.executed_commands().is_empty());
    let out = h
        .registry
        .invoke(
            Actor::Human,
            "util.github.logout",
            json!({ "vps_id": h.vps_id }),
        )
        .await
        .unwrap();
    assert_eq!(out, json!({ "signed_out": true }));
    assert!(
        h.server
            .executed_commands()
            .iter()
            .any(|c| c.contains("gh auth logout"))
    );
}

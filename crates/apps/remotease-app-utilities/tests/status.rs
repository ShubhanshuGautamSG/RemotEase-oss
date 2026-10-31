//! Task 7 acceptance: `util.gh_runner.status` is an instant read, not a
//! job. No record ⇒ `installed: false` (never an error). A record ⇒
//! best-effort `ssh.exec` reads for live service state and log tail.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use remotease_app_utilities::StatusCapability;
use remotease_app_utilities::core::{self, GhRunnerRecord};
use remotease_inventory::{Inventory, NewVps};
use remotease_registry::{Actor, NoopJobs, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::json;
use tempfile::tempdir;

const ROOT_PASSWORD: &str = "root-password";

fn status_shell() -> impl Fn(&str, &[String]) -> (u32, String, String) + Send + Sync {
    |cmd: &str, _prior: &[String]| {
        if cmd.starts_with("systemctl is-active") {
            (0, "active\n".to_string(), String::new())
        } else if cmd.starts_with("journalctl") {
            (0, "runner: listening for jobs\n".to_string(), String::new())
        } else {
            (0, String::new(), String::new())
        }
    }
}

#[tokio::test]
async fn status_reports_not_installed_when_no_record_exists() {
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
    let password_ref = secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let server = TestServer::start_scripted(ROOT_PASSWORD, true, Box::new(status_shell())).await;
    let vps_id = inventory
        .add_vps(NewVps {
            name: "box".into(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: server.addr.port(),
            ssh_user: "root".into(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(NoopJobs));
    remotease_platform_caps::register_with_home(&registry, None);
    registry.register(Arc::new(StatusCapability));

    let out = registry
        .invoke(
            Actor::Human,
            "util.gh_runner.status",
            json!({ "vps_id": vps_id, "name": "nope" }),
        )
        .await
        .unwrap();
    assert_eq!(out["installed"], false);
    assert!(out["record"].is_null());
}

#[tokio::test]
async fn status_reports_best_effort_state_when_a_record_exists() {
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
    let password_ref = secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let server = TestServer::start_scripted(ROOT_PASSWORD, true, Box::new(status_shell())).await;
    let vps_id = inventory
        .add_vps(NewVps {
            name: "box".into(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: server.addr.port(),
            ssh_user: "root".into(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let record = GhRunnerRecord {
        vps_id,
        name: "default".into(),
        repo_url: "https://github.com/acme/widgets".into(),
        labels: "self-hosted".into(),
        runner_version: "2.338.1".into(),
        work_dir: "/opt/gh-runner/default".into(),
        service_name: "actions.runner.default".into(),
        installed_at: 0,
        status: "installed".into(),
    };
    inventory
        .kv(core::KV_SCOPE)
        .set(&core::kv_key(vps_id, "default"), &record)
        .await
        .unwrap();

    let registry = Registry::new(inventory.clone(), secrets, Arc::new(NoopJobs));
    remotease_platform_caps::register_with_home(&registry, None);
    registry.register(Arc::new(StatusCapability));

    let out = registry
        .invoke(
            Actor::Human,
            "util.gh_runner.status",
            json!({ "vps_id": vps_id, "name": "default" }),
        )
        .await
        .unwrap();
    assert_eq!(out["installed"], true);
    assert_eq!(out["service_state"], "active");
    assert!(
        out["log_tail"]
            .as_str()
            .unwrap()
            .contains("listening for jobs")
    );
}

#[tokio::test]
async fn status_rejects_invalid_service_name() {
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
    let password_ref = secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let server = TestServer::start_scripted(ROOT_PASSWORD, true, Box::new(status_shell())).await;
    let vps_id = inventory
        .add_vps(NewVps {
            name: "box".into(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: server.addr.port(),
            ssh_user: "root".into(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let record = GhRunnerRecord {
        vps_id,
        name: "default".into(),
        repo_url: "https://github.com/acme/widgets".into(),
        labels: "self-hosted".into(),
        runner_version: "2.338.1".into(),
        work_dir: "/opt/gh-runner/default".into(),
        service_name: "actions.runner.default;touch /tmp/remotease-status-pwned".into(),
        installed_at: 0,
        status: "installed".into(),
    };
    inventory
        .kv(core::KV_SCOPE)
        .set(&core::kv_key(vps_id, "default"), &record)
        .await
        .unwrap();

    let registry = Registry::new(inventory.clone(), secrets, Arc::new(NoopJobs));
    remotease_platform_caps::register_with_home(&registry, None);
    registry.register(Arc::new(StatusCapability));

    let err = registry
        .invoke(
            Actor::Human,
            "util.gh_runner.status",
            json!({ "vps_id": vps_id, "name": "default" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert!(server.executed_commands().is_empty());
}

//! `ssh.exec`'s optional `user` field: omitted behaves exactly like today
//! (orchestration identity, unwrapped command); a different OS user with
//! no `vps_user_credentials` row runs via `sudo -u <user>`.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use remotease_inventory::{Inventory, NewVps};
use remotease_registry::{Actor, NoopJobs, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

struct Harness {
    _dir: TempDir,
    registry: Registry,
    inventory: Inventory,
    secrets: Arc<SecretStore>,
}

async fn harness() -> Harness {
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
    let registry = Registry::new(inventory.clone(), secrets.clone(), Arc::new(NoopJobs));
    remotease_platform_caps::register_with_home(&registry, None);
    Harness {
        _dir: dir,
        registry,
        inventory,
        secrets,
    }
}

async fn add_box(h: &Harness, server: &TestServer) -> i64 {
    let password_ref = h
        .secrets
        .put(SecretKind::Password, server.password.as_bytes())
        .unwrap();
    h.inventory
        .add_vps(NewVps {
            name: "box".to_string(),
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
        .id
}

async fn invoke(
    h: &Harness,
    name: &str,
    input: Value,
) -> Result<Value, remotease_registry::CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

#[tokio::test]
async fn omitted_user_is_unwrapped_orchestration_identity() {
    let h = harness().await;
    let server = TestServer::start().await;
    let vps_id = add_box(&h, &server).await;

    let out = invoke(
        &h,
        "ssh.exec",
        json!({ "vps_id": vps_id, "cmd": "echo hi" }),
    )
    .await
    .unwrap();
    assert_eq!(out["stdout"], json!("hi\n"));
    assert_eq!(server.executed_commands(), vec!["echo hi".to_string()]);
}

#[tokio::test]
async fn user_without_credential_runs_via_sudo() {
    let h = harness().await;
    let server = TestServer::start().await;
    let vps_id = add_box(&h, &server).await;

    let _ = invoke(
        &h,
        "ssh.exec",
        json!({ "vps_id": vps_id, "cmd": "echo hi", "user": "alice" }),
    )
    .await;
    let executed = server.executed_commands();
    assert_eq!(executed.len(), 1);
    assert!(
        executed[0].starts_with("sudo -u 'alice' -H bash -c "),
        "expected sudo wrapper, got {:?}",
        executed[0]
    );
}

//! `exec_as` / credential resolution: direct-own-credential, box-identity,
//! and sudo-fallback paths across `(vps_id, os_user)`.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use remotease_inventory::{Inventory, NewVps};
use remotease_secrets::{SecretKind, SecretRef, SecretStore};
use remotease_ssh::SshPool;
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;

async fn fixture() -> (tempfile::TempDir, SecretStore, Inventory) {
    let dir = tempfile::tempdir().unwrap();
    let secrets = open_store(dir.path()).await;
    let inventory = Inventory::open(&dir.path().join("inv.db")).await.unwrap();
    (dir, secrets, inventory)
}

async fn open_store(dir: &std::path::Path) -> SecretStore {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        SecretStore::open(&dir, &SecretString::from("test-passphrase"))
    })
    .await
    .unwrap()
    .unwrap()
}

async fn put(store: SecretStore, kind: SecretKind, material: &[u8]) -> (SecretStore, SecretRef) {
    let material = material.to_vec();
    tokio::task::spawn_blocking(move || {
        let store = store;
        let r = store.put(kind, &material).unwrap();
        (store, r)
    })
    .await
    .unwrap()
}

fn vps_for(server: &TestServer, password_ref: Option<SecretRef>) -> NewVps {
    NewVps {
        name: "test-box".into(),
        provider: None,
        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        ssh_port: server.addr.port(),
        ssh_user: "root".into(),
        key_ref: None,
        password_ref,
        external_id: None,
    }
}

#[tokio::test]
async fn os_user_matching_ssh_user_runs_unwrapped() {
    let server = TestServer::start().await;
    let (_dir, store, inventory) = fixture().await;
    let (store, password_ref) = put(store, SecretKind::Password, server.password.as_bytes()).await;
    let pool = SshPool::new(Arc::new(store), inventory.clone());
    let id = inventory
        .add_vps(vps_for(&server, Some(password_ref)))
        .await
        .unwrap()
        .id;

    let out = pool.exec_as(id, "root", "echo hi").await.unwrap();
    assert_eq!(out.stdout, "hi\n");
    assert_eq!(server.executed_commands(), vec!["echo hi".to_string()]);
}

#[tokio::test]
async fn os_user_with_no_credential_falls_back_to_sudo() {
    let server = TestServer::start().await;
    let (_dir, store, inventory) = fixture().await;
    let (store, password_ref) = put(store, SecretKind::Password, server.password.as_bytes()).await;
    let pool = SshPool::new(Arc::new(store), inventory.clone());
    let id = inventory
        .add_vps(vps_for(&server, Some(password_ref)))
        .await
        .unwrap()
        .id;

    // alice has no vps_user_credentials row -> sudo fallback via root.
    let _ = pool.exec_as(id, "alice", "echo hi").await;
    let executed = server.executed_commands();
    assert_eq!(executed.len(), 1);
    assert!(
        executed[0].starts_with("sudo -u 'alice' -H bash -c "),
        "expected sudo wrapper, got {:?}",
        executed[0]
    );
    assert!(executed[0].contains("echo hi"));
}

#[tokio::test]
async fn os_user_with_own_credential_connects_directly() {
    let server = TestServer::start().await;
    let (_dir, store, inventory) = fixture().await;
    // Box-level password is deliberately wrong — proves alice's own
    // credential is what's used, not a sudo-fallback via root.
    let (store, bad_password_ref) = put(store, SecretKind::Password, b"wrong-password").await;
    let (store, alice_password_ref) =
        put(store, SecretKind::Password, server.password.as_bytes()).await;
    let pool = SshPool::new(Arc::new(store), inventory.clone());
    let id = inventory
        .add_vps(vps_for(&server, Some(bad_password_ref)))
        .await
        .unwrap()
        .id;
    inventory
        .put_user_credential(id, "alice", None, Some(&alice_password_ref))
        .await
        .unwrap();

    let out = pool.exec_as(id, "alice", "echo hi").await.unwrap();
    assert_eq!(out.stdout, "hi\n");
    // Direct login — no sudo wrapper.
    assert_eq!(server.executed_commands(), vec!["echo hi".to_string()]);

    // root still uses the (wrong) box-level password and fails auth.
    let err = pool.exec_as(id, "root", "echo hi").await;
    assert!(err.is_err());
}

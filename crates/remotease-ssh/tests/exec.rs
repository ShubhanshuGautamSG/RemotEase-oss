use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use remotease_inventory::{Inventory, NewVps};
use remotease_secrets::{SecretKind, SecretRef, SecretStore};
use remotease_ssh::testserver::TestServer;
use remotease_ssh::{SshError, SshPool};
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

/// `SecretStore` does blocking I/O; stash a secret off the runtime thread.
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

fn vps_for(
    server: &TestServer,
    key_ref: Option<SecretRef>,
    password_ref: Option<SecretRef>,
) -> NewVps {
    NewVps {
        name: "test-box".into(),
        provider: None,
        ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        ssh_port: server.addr.port(),
        ssh_user: "root".into(),
        key_ref,
        password_ref,
        external_id: None,
    }
}

#[tokio::test]
async fn exec_returns_stdout_stderr_and_exit_code() {
    let server = TestServer::start().await;
    let (_dir, store, inventory) = fixture().await;
    let (store, password_ref) = put(store, SecretKind::Password, server.password.as_bytes()).await;
    let pool = SshPool::new(Arc::new(store), inventory.clone());

    let id = inventory
        .add_vps(vps_for(&server, None, Some(password_ref)))
        .await
        .unwrap()
        .id;

    let out = pool.exec(id, "echo hello").await.unwrap();
    assert_eq!(out.stdout, "hello\n");
    assert_eq!(out.exit, 0);

    let out = pool.exec(id, "uname").await.unwrap();
    assert!(out.stdout.contains("Linux"));

    let out = pool.exec(id, "nosuchcmd").await.unwrap();
    assert_ne!(out.exit, 0);
    assert!(!out.stderr.is_empty());
}

#[tokio::test]
async fn password_auth_works_for_import_path() {
    let server = TestServer::start().await;
    let (_dir, store, inventory) = fixture().await;
    let (store, password_ref) = put(store, SecretKind::Password, server.password.as_bytes()).await;
    let pool = SshPool::new(Arc::new(store), inventory.clone());

    let id = inventory
        .add_vps(vps_for(&server, None, Some(password_ref)))
        .await
        .unwrap()
        .id;

    let out = pool.exec(id, "echo via-password").await.unwrap();
    assert_eq!(out.stdout.trim_end(), "via-password");
    assert_eq!(out.exit, 0);
}

#[tokio::test]
async fn key_auth_works() {
    let server = TestServer::start().await;
    let (_dir, store, inventory) = fixture().await;
    let (store, key_ref) = put(
        store,
        SecretKind::SshKey,
        server.client_key_pem().as_bytes(),
    )
    .await;
    let pool = SshPool::new(Arc::new(store), inventory.clone());

    let id = inventory
        .add_vps(vps_for(&server, Some(key_ref), None))
        .await
        .unwrap()
        .id;

    let out = pool.exec(id, "echo via-key").await.unwrap();
    assert_eq!(out.stdout.trim_end(), "via-key");
}

#[tokio::test]
async fn first_connect_pins_host_key_and_verify_probe_succeeds() {
    let server = TestServer::start().await;
    let (_dir, store, inventory) = fixture().await;
    let (store, password_ref) = put(store, SecretKind::Password, server.password.as_bytes()).await;
    let pool = SshPool::new(Arc::new(store), inventory.clone());

    let id = inventory
        .add_vps(vps_for(&server, None, Some(password_ref)))
        .await
        .unwrap()
        .id;

    pool.exec(id, "echo first").await.unwrap();

    let row = inventory.get_vps(id).await.unwrap();
    assert_eq!(
        row.host_key_fp.as_deref(),
        Some(server.host_key_fp.as_str())
    );
    // The verified key lands as an OpenSSH line — the material
    // `ssh.forward` writes into the managed known_hosts file.
    let openssh = row.host_key.unwrap();
    assert_eq!(&openssh[..12], "ssh-ed25519 ");

    // A second, fresh connection against the pinned key must succeed.
    pool.verify_probe(id).await.unwrap();
}

#[tokio::test]
async fn host_key_mismatch_hard_fails() {
    let server_a = TestServer::start().await;
    let (_dir, store, inventory) = fixture().await;
    let (store, password_ref) =
        put(store, SecretKind::Password, server_a.password.as_bytes()).await;
    let pool = SshPool::new(Arc::new(store), inventory.clone());

    let id = inventory
        .add_vps(vps_for(&server_a, None, Some(password_ref)))
        .await
        .unwrap()
        .id;

    pool.exec(id, "echo pinned").await.unwrap();
    let pinned = inventory.get_vps(id).await.unwrap().host_key_fp.unwrap();

    // A second server with a different host key stands in for a MITM.
    let server_b = TestServer::start().await;
    assert_ne!(server_a.host_key_fp, server_b.host_key_fp);
    sqlx::query("UPDATE vps SET ssh_port = ? WHERE id = ?")
        .bind(i64::from(server_b.addr.port()))
        .bind(id)
        .execute(inventory.pool())
        .await
        .unwrap();

    let err = pool.exec(id, "echo attack").await.unwrap_err();
    match err {
        SshError::HostKeyChanged { expected, got } => {
            assert_eq!(expected, pinned);
            assert_eq!(got, server_b.host_key_fp);
        }
        other => panic!("expected HostKeyChanged, got {other:?}"),
    }
}

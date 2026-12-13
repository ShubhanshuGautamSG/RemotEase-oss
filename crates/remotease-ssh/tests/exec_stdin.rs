//! `exec_with_stdin`: material that must not appear on a command line
//! reaches the remote command's stdin instead.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use remotease_inventory::{Inventory, NewVps};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::SshPool;
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;

#[tokio::test]
async fn stdin_reaches_the_command_and_not_its_command_line() {
    let server = TestServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("inv.db")).await.unwrap();
    let secrets = SecretStore::open(dir.path(), &SecretString::from("test-passphrase")).unwrap();
    let password_ref = secrets
        .put(SecretKind::Password, server.password.as_bytes())
        .unwrap();
    let id = inventory
        .add_vps(NewVps {
            name: "test-box".into(),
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
    let pool = SshPool::new(Arc::new(secrets), inventory);

    let out = pool
        .exec_with_stdin(id, "cat", b"stdin-marker\n")
        .await
        .unwrap();

    assert_eq!(out.stdout, "stdin-marker\n");
    assert_eq!(out.exit, 0);
    assert_eq!(server.executed_commands(), vec!["cat".to_string()]);
    assert_eq!(server.received_stdin(), vec!["stdin-marker\n".to_string()]);

    // The cached connection still serves plain commands afterwards.
    assert_eq!(pool.exec(id, "echo hi").await.unwrap().stdout, "hi\n");
}

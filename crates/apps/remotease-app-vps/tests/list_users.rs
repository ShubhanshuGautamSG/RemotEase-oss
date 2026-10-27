//! `vps.list_users`: pure `getent passwd` parsing/filtering (keeps root and
//! real uid>=1000 login users, excludes system/nologin accounts, sorts
//! with the box's ssh_user first) plus an end-to-end capability test
//! against the in-process SSH server.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use remotease_app_vps::{core, register};
use remotease_inventory::{Inventory, NewVps};
use remotease_registry::{Actor, NoopJobs, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::json;
use tempfile::{TempDir, tempdir};

const FIXTURE: &str = "\
root:x:0:0:root:/root:/bin/bash
daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin
sync:x:4:65534:sync:/bin:/bin/sync
www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin
bob:x:1001:1001:bob:/home/bob:/bin/bash
alice:x:1000:1000:alice:/home/alice:/bin/bash
";

#[test]
fn keeps_root_and_real_users_sorted_with_ssh_user_first() {
    let users = core::parse_passwd(FIXTURE, "bob");
    let names: Vec<&str> = users.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(names, vec!["bob", "alice", "root"]);
    assert_eq!(
        users.iter().find(|u| u.name == "alice").unwrap().home,
        "/home/alice"
    );
}

#[test]
fn ssh_user_not_in_passwd_output_still_sorts_the_rest_alphabetically() {
    let users = core::parse_passwd(FIXTURE, "root");
    let names: Vec<&str> = users.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(names, vec!["root", "alice", "bob"]);
}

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
    remotease_platform_caps::register(&registry);
    register(&registry);
    Harness {
        _dir: dir,
        registry,
        inventory,
        secrets,
    }
}

#[tokio::test]
async fn list_users_capability_reaches_through_ssh_exec() {
    let h = harness().await;
    let server = TestServer::start_scripted(
        "list-users-test-password",
        false,
        |cmd: &str, _prior: &[String]| {
            if cmd == "getent passwd" {
                (0, FIXTURE.to_string(), String::new())
            } else {
                (0, String::new(), String::new())
            }
        },
    )
    .await;
    let password_ref = h
        .secrets
        .put(SecretKind::Password, server.password.as_bytes())
        .unwrap();
    let vps_id = h
        .inventory
        .add_vps(NewVps {
            name: "box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: server.addr.port(),
            ssh_user: "bob".to_string(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let out = h
        .registry
        .invoke(Actor::Human, "vps.list_users", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    let names: Vec<&str> = out["users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["bob", "alice", "root"]);
}

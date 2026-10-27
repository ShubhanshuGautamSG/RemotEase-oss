//! `inventory.vps_user_credentials.put/list/remove` — the primitive layer
//! behind the `vps` app's `vps.user_credentials.*` capabilities.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use remotease_inventory::{Inventory, NewVps};
use remotease_registry::{Actor, CapabilityError, NoopJobs, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

struct Harness {
    _dir: TempDir,
    registry: Registry,
    inventory: Inventory,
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
    }
}

async fn add_box(h: &Harness) -> i64 {
    h.inventory
        .add_vps(NewVps {
            name: "box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: 22,
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: None,
            external_id: None,
        })
        .await
        .unwrap()
        .id
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

#[tokio::test]
async fn put_list_remove_round_trip() {
    let h = harness().await;
    let vps_id = add_box(&h).await;

    let listed = invoke(
        &h,
        "inventory.vps_user_credentials.list",
        json!({ "vps_id": vps_id }),
    )
    .await
    .unwrap();
    assert_eq!(listed["credentials"], json!([]));

    invoke(
        &h,
        "inventory.vps_user_credentials.put",
        json!({ "vps_id": vps_id, "os_user": "alice", "password_ref": "password:abc" }),
    )
    .await
    .unwrap();

    let listed = invoke(
        &h,
        "inventory.vps_user_credentials.list",
        json!({ "vps_id": vps_id }),
    )
    .await
    .unwrap();
    let creds = listed["credentials"].as_array().unwrap();
    assert_eq!(creds.len(), 1);
    assert_eq!(creds[0]["os_user"], json!("alice"));
    assert_eq!(creds[0]["password_ref"], json!("password:abc"));

    invoke(
        &h,
        "inventory.vps_user_credentials.remove",
        json!({ "vps_id": vps_id, "os_user": "alice" }),
    )
    .await
    .unwrap();

    let listed = invoke(
        &h,
        "inventory.vps_user_credentials.list",
        json!({ "vps_id": vps_id }),
    )
    .await
    .unwrap();
    assert_eq!(listed["credentials"], json!([]));
}

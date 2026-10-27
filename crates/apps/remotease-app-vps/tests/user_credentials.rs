//! `vps.user_credentials.add/list/remove` — seal a per-user SSH credential
//! the same way `vps.import` seals the box-level one (`secrets.put`), then
//! store the ref under `vps_user_credentials`. `list` never echoes ref
//! strings or material, only `{os_user, kind}`.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use remotease_app_vps::register;
use remotease_inventory::{Inventory, NewVps};
use remotease_registry::{Actor, NoopJobs, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::json;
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
    register(&registry);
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

#[tokio::test]
async fn add_list_remove_round_trip_never_echoes_ref_or_material() {
    let h = harness().await;
    let vps_id = add_box(&h).await;

    let listed = h
        .registry
        .invoke(
            Actor::Human,
            "vps.user_credentials.list",
            json!({ "vps_id": vps_id }),
        )
        .await
        .unwrap();
    assert_eq!(listed["credentials"], json!([]));

    let added = h
        .registry
        .invoke(
            Actor::Human,
            "vps.user_credentials.add",
            json!({
                "vps_id": vps_id,
                "os_user": "alice",
                "kind": "password",
                "value": "alice-secret-password"
            }),
        )
        .await
        .unwrap();
    assert_eq!(added["os_user"], json!("alice"));
    assert_eq!(added["kind"], json!("password"));
    // Never the raw value, never a ref string.
    let added_str = added.to_string();
    assert!(!added_str.contains("alice-secret-password"));
    assert!(!added_str.contains("password:"));

    let listed = h
        .registry
        .invoke(
            Actor::Human,
            "vps.user_credentials.list",
            json!({ "vps_id": vps_id }),
        )
        .await
        .unwrap();
    let creds = listed["credentials"].as_array().unwrap();
    assert_eq!(creds.len(), 1);
    assert_eq!(creds[0], json!({ "os_user": "alice", "kind": "password" }));

    h.registry
        .invoke(
            Actor::Human,
            "vps.user_credentials.remove",
            json!({ "vps_id": vps_id, "os_user": "alice" }),
        )
        .await
        .unwrap();

    let listed = h
        .registry
        .invoke(
            Actor::Human,
            "vps.user_credentials.list",
            json!({ "vps_id": vps_id }),
        )
        .await
        .unwrap();
    assert_eq!(listed["credentials"], json!([]));
}

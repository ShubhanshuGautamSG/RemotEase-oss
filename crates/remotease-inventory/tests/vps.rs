use std::net::{IpAddr, Ipv4Addr};

use remotease_inventory::{Inventory, InventoryError, NewVps, VpsStatus};
use remotease_secrets::SecretRef;

fn sample(name: &str) -> NewVps {
    NewVps {
        name: name.to_string(),
        provider: Some("hetzner".to_string()),
        ip: IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)),
        ssh_port: 22,
        ssh_user: "root".to_string(),
        key_ref: Some(SecretRef("ssh_key:01JTEST".to_string())),
        password_ref: Some(SecretRef("password:01JTEST".to_string())),
        external_id: None,
    }
}

#[tokio::test]
async fn add_get_list_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("inventory.db"))
        .await
        .unwrap();

    let v = inv.add_vps(sample("web-1")).await.unwrap();
    assert!(v.id > 0);
    assert_eq!(v.name, "web-1");
    assert_eq!(v.provider.as_deref(), Some("hetzner"));
    assert_eq!(v.ip, IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)));
    assert_eq!(v.ssh_port, 22);
    assert_eq!(v.ssh_user, "root");
    assert_eq!(v.key_ref.as_ref().unwrap().0, "ssh_key:01JTEST");
    assert_eq!(v.password_ref.as_ref().unwrap().0, "password:01JTEST");
    assert_eq!(v.status, VpsStatus::Imported);

    let got = inv.get_vps(v.id).await.unwrap();
    assert_eq!(got.name, "web-1");

    let list = inv.list_vps().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, v.id);

    inv.set_status(v.id, VpsStatus::Hardened).await.unwrap();
    assert_eq!(inv.get_vps(v.id).await.unwrap().status, VpsStatus::Hardened);

    inv.set_host_key(v.id, "SHA256:abc123", Some("ssh-ed25519 AAAAtest"))
        .await
        .unwrap();
    assert_eq!(
        inv.get_vps(v.id).await.unwrap().host_key_fp.as_deref(),
        Some("SHA256:abc123")
    );
}

#[tokio::test]
async fn set_host_key_rotation_without_key_clears_stale_material() {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("inventory.db"))
        .await
        .unwrap();
    let v = inv.add_vps(sample("rot")).await.unwrap();

    inv.set_host_key(v.id, "SHA256:aaa", Some("ssh-ed25519 AAAAold"))
        .await
        .unwrap();

    // A bare fp rotation must drop the old key line — a stale pin would
    // assert the wrong key material for the new fp. The forward probe
    // backfills on next connect.
    inv.set_host_key(v.id, "SHA256:bbb", None).await.unwrap();
    let got = inv.get_vps(v.id).await.unwrap();
    assert_eq!(got.host_key_fp.as_deref(), Some("SHA256:bbb"));
    assert_eq!(got.host_key.as_deref(), None);

    // Same-fp writes still keep the stored line when no key is passed.
    inv.set_host_key(v.id, "SHA256:bbb", Some("ssh-ed25519 AAAAnew"))
        .await
        .unwrap();
    inv.set_host_key(v.id, "SHA256:bbb", None).await.unwrap();
    let got = inv.get_vps(v.id).await.unwrap();
    assert_eq!(got.host_key.as_deref(), Some("ssh-ed25519 AAAAnew"));
}

#[tokio::test]
async fn app_kv_is_scoped_per_app() {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("inventory.db"))
        .await
        .unwrap();

    inv.kv("a").set("k", 1).await.unwrap();

    assert_eq!(inv.kv("a").get::<i64>("k").await.unwrap(), Some(1));
    // Scoped: app "b" cannot see app "a"'s key.
    assert_eq!(inv.kv("b").get::<i64>("k").await.unwrap(), None);
}

#[tokio::test]
async fn open_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inventory.db");

    let inv1 = Inventory::open(&path).await.unwrap();
    inv1.add_vps(sample("persisted")).await.unwrap();
    drop(inv1);

    // Reopening the same file runs migrations again without error or data loss.
    let inv2 = Inventory::open(&path).await.unwrap();
    let list = inv2.list_vps().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, "persisted");

    // Open a second handle concurrently — migrations stay idempotent.
    let inv3 = Inventory::open(&path).await.unwrap();
    assert_eq!(inv3.list_vps().await.unwrap().len(), 1);
}

#[tokio::test]
async fn corrupt_ssh_port_errors() {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("inventory.db"))
        .await
        .unwrap();

    let v = inv.add_vps(sample("bad-port")).await.unwrap();
    sqlx::query("UPDATE vps SET ssh_port = 70000 WHERE id = ?")
        .bind(v.id)
        .execute(inv.pool())
        .await
        .unwrap();

    let err = inv.get_vps(v.id).await.unwrap_err();
    assert!(
        matches!(err, InventoryError::Corrupt(_)),
        "expected Corrupt, got {err:?}"
    );
    assert!(matches!(
        inv.list_vps().await.unwrap_err(),
        InventoryError::Corrupt(_)
    ));
}

#[tokio::test]
async fn get_missing_vps_errors() {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("inventory.db"))
        .await
        .unwrap();
    assert!(inv.get_vps(42).await.is_err());
}

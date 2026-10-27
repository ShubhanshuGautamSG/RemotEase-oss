use std::net::{IpAddr, Ipv4Addr};

use remotease_inventory::{Inventory, NewVps};
use remotease_secrets::SecretRef;

async fn open() -> (tempfile::TempDir, Inventory) {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("inventory.db"))
        .await
        .unwrap();
    (dir, inv)
}

fn sample_vps(name: &str) -> NewVps {
    NewVps {
        name: name.to_string(),
        provider: None,
        ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        ssh_port: 22,
        ssh_user: "root".to_string(),
        key_ref: None,
        password_ref: None,
        external_id: None,
    }
}

#[tokio::test]
async fn put_list_remove_round_trips() {
    let (_d, inv) = open().await;
    let vps_id = inv.add_vps(sample_vps("box1")).await.unwrap().id;

    assert!(
        inv.get_user_credential(vps_id, "alice")
            .await
            .unwrap()
            .is_none()
    );

    let cred = inv
        .put_user_credential(vps_id, "alice", Some(&SecretRef("key:abc".into())), None)
        .await
        .unwrap();
    assert_eq!(cred.os_user, "alice");
    assert_eq!(cred.key_ref, Some(SecretRef("key:abc".into())));
    assert_eq!(cred.password_ref, None);

    let listed = inv.list_user_credentials(vps_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].os_user, "alice");

    inv.remove_user_credential(vps_id, "alice").await.unwrap();
    assert!(
        inv.get_user_credential(vps_id, "alice")
            .await
            .unwrap()
            .is_none()
    );
    assert!(inv.list_user_credentials(vps_id).await.unwrap().is_empty());
}

#[tokio::test]
async fn put_is_idempotent_upsert() {
    let (_d, inv) = open().await;
    let vps_id = inv.add_vps(sample_vps("box2")).await.unwrap().id;

    inv.put_user_credential(vps_id, "bob", Some(&SecretRef("key:v1".into())), None)
        .await
        .unwrap();
    inv.put_user_credential(vps_id, "bob", None, Some(&SecretRef("password:v2".into())))
        .await
        .unwrap();

    let listed = inv.list_user_credentials(vps_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key_ref, None);
    assert_eq!(
        listed[0].password_ref,
        Some(SecretRef("password:v2".into()))
    );
}

#[tokio::test]
async fn remove_missing_is_not_found() {
    let (_d, inv) = open().await;
    let vps_id = inv.add_vps(sample_vps("box3")).await.unwrap().id;
    let err = inv.remove_user_credential(vps_id, "nobody").await;
    assert!(err.is_err());
}

//! Task 10 acceptance (import + probe): `vps.import` against the Task-5
//! in-process SSH server, and `vps.probe` refreshing status + host key.
//!
//! - import stores the password under an opaque `password:` ref — the raw
//!   password bytes appear in no file in the data dir (DB, WAL, secrets.age).
//! - a successful import probes the box (`uname -sm`), pins the host key,
//!   and flips the row to `reachable`.
//! - an unreachable box leaves the row `unreachable` and errors, naming the
//!   row id so the caller can probe it later.
//! - `vps.probe` refreshes status + host-key pin on an existing row.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use remotease_app_vps::register;
use remotease_inventory::{Inventory, NewVps, VpsStatus};
use remotease_registry::{Actor, NoopJobs, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::testserver::TestServer;
use russh::keys::{Algorithm, PrivateKey};
use secrecy::SecretString;
use serde_json::json;
use tempfile::{TempDir, tempdir};

const ROOT_PASSWORD: &str = "import-test-root-password";

struct Harness {
    dir: TempDir,
    registry: Registry,
    inventory: Inventory,
    secrets: Arc<SecretStore>,
    server: TestServer,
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
    let server = TestServer::start_with(
        PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap(),
        PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap(),
        ROOT_PASSWORD,
    )
    .await;
    let registry = Registry::new(inventory.clone(), secrets.clone(), Arc::new(NoopJobs));
    remotease_platform_caps::register(&registry);
    register(&registry);
    Harness {
        dir,
        registry,
        inventory,
        secrets,
        server,
    }
}

/// Every file under `dir` must be free of the raw password bytes — the
/// SQLite DB, its WAL, the age blob, and any log file. Plaintext at rest
/// anywhere is a leak.
fn assert_password_absent(dir: &Path) {
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        for entry in std::fs::read_dir(&p).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !bytes
                        .windows(ROOT_PASSWORD.len())
                        .any(|w| w == ROOT_PASSWORD.as_bytes()),
                    "raw password found at rest in {}",
                    path.display()
                );
            }
        }
    }
}

#[tokio::test]
async fn import_probes_and_stores_password_as_ref_only() {
    let h = harness().await;
    let out = h
        .registry
        .invoke(
            Actor::Human,
            "vps.import",
            json!({
                "ip": "127.0.0.1",
                "ssh_port": h.server.addr.port(),
                "root_password": ROOT_PASSWORD,
                "name": "web-1",
            }),
        )
        .await
        .unwrap();

    // The response carries refs and probe facts — never the password.
    assert!(!out.to_string().contains(ROOT_PASSWORD));
    assert_eq!(out["probe"]["uname"], json!("Linux x86_64"));

    let id = out["vps"]["id"].as_i64().expect("vps id in output");
    let row = h.inventory.get_vps(id).await.unwrap();
    assert_eq!(row.name, "web-1");
    assert_eq!(row.ssh_user, "root");
    assert_eq!(row.ssh_port, h.server.addr.port());
    assert_eq!(row.status, VpsStatus::Reachable);
    assert!(row.key_ref.is_none());
    let pref = row.password_ref.expect("password_ref set");
    assert!(pref.0.starts_with("password:"), "opaque ref: {}", pref.0);
    // Probing pinned the host key on first connect.
    assert_eq!(
        row.host_key_fp.as_deref(),
        Some(h.server.host_key_fp.as_str())
    );

    // The probe ran on the fake box over password auth.
    assert!(
        h.server
            .executed_commands()
            .iter()
            .any(|c| c == "uname -sm"),
        "import must probe via ssh: {:?}",
        h.server.executed_commands()
    );

    assert_password_absent(h.dir.path());
}

#[tokio::test]
async fn import_rejects_out_of_range_port() {
    let h = harness().await;
    for bad in [json!(-1), json!(70000), json!("22")] {
        let err = h
            .registry
            .invoke(
                Actor::Human,
                "vps.import",
                json!({
                    "ip": "127.0.0.1",
                    "ssh_port": bad,
                    "root_password": ROOT_PASSWORD,
                }),
            )
            .await
            .expect_err("out-of-range ssh_port must be rejected, not defaulted");
        assert!(
            err.to_string().contains("invalid input"),
            "expected schema/invalid-input error, got: {err}"
        );
    }
    // Nothing was imported.
    assert!(h.inventory.list_vps().await.unwrap().is_empty());
}

#[tokio::test]
async fn import_unreachable_box_marks_row_and_errors() {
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
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(NoopJobs));
    remotease_platform_caps::register(&registry);
    register(&registry);

    // A port that was briefly bound then released: nothing listens there.
    let dead_port = {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        l.local_addr().unwrap().port()
    };

    let err = registry
        .invoke(
            Actor::Human,
            "vps.import",
            json!({
                "ip": "127.0.0.1",
                "ssh_port": dead_port,
                "root_password": ROOT_PASSWORD,
                "name": "dead-box",
            }),
        )
        .await
        .expect_err("import of an unreachable box must fail");
    assert!(
        err.to_string().contains("unreachable"),
        "error should name the failure: {err}"
    );

    // The row stays (import is durably recorded) but is flagged unreachable,
    // with the password still held under its ref for a later probe.
    let rows = inventory.list_vps().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, VpsStatus::Unreachable);
    assert!(rows[0].password_ref.is_some());

    assert_password_absent(dir.path());
}

#[tokio::test]
async fn probe_refreshes_status_and_host_key() {
    let h = harness().await;
    // A row created out-of-band (no pin yet), pointing at the live server.
    let password_ref = h
        .secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let vps_id = h
        .inventory
        .add_vps(NewVps {
            name: "box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: h.server.addr.port(),
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let out = h
        .registry
        .invoke(Actor::Human, "vps.probe", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["status"], json!("reachable"));
    assert_eq!(out["uname"], json!("Linux x86_64"));
    assert_eq!(out["host_key_fp"], json!(h.server.host_key_fp));

    let row = h.inventory.get_vps(vps_id).await.unwrap();
    assert_eq!(row.status, VpsStatus::Reachable);
    assert_eq!(
        row.host_key_fp.as_deref(),
        Some(h.server.host_key_fp.as_str())
    );
}

#[tokio::test]
async fn probe_on_dead_box_marks_unreachable() {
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
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(NoopJobs));
    remotease_platform_caps::register(&registry);
    register(&registry);

    let dead_port = {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        l.local_addr().unwrap().port()
    };
    let vps_id = inventory
        .add_vps(NewVps {
            name: "gone".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: dead_port,
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let err = registry
        .invoke(Actor::Human, "vps.probe", json!({ "vps_id": vps_id }))
        .await
        .expect_err("probe of a dead box must fail");
    assert!(!err.to_string().contains(ROOT_PASSWORD));

    let row = inventory.get_vps(vps_id).await.unwrap();
    assert_eq!(row.status, VpsStatus::Unreachable);
}

#[tokio::test]
async fn cleanup_refuses_a_reachable_box() {
    let h = harness().await;
    let password_ref = h
        .secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let vps_id = h
        .inventory
        .add_vps(NewVps {
            name: "box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: h.server.addr.port(),
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;
    h.inventory
        .set_status(vps_id, VpsStatus::Reachable)
        .await
        .unwrap();

    let err = h
        .registry
        .invoke(Actor::Human, "vps.cleanup", json!({ "vps_id": vps_id }))
        .await
        .expect_err("a reachable box must not be cleanable");
    assert_eq!(err.code(), "invalid_input", "{err}");
    assert!(
        h.inventory.get_vps(vps_id).await.is_ok(),
        "row must survive"
    );
}

#[tokio::test]
async fn cleanup_deletes_a_destroyed_row_and_its_secret() {
    let h = harness().await;
    let password_ref = h
        .secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let vps_id = h
        .inventory
        .add_vps(NewVps {
            name: "box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: h.server.addr.port(),
            ssh_user: "root".to_string(),
            key_ref: Some(password_ref.clone()),
            password_ref: Some(password_ref.clone()),
            external_id: None,
        })
        .await
        .unwrap()
        .id;
    h.inventory
        .set_status(vps_id, VpsStatus::Destroyed)
        .await
        .unwrap();

    h.registry
        .invoke(Actor::Human, "vps.cleanup", json!({ "vps_id": vps_id }))
        .await
        .unwrap();

    let err = h.inventory.get_vps(vps_id).await.unwrap_err();
    assert!(matches!(err, remotease_inventory::InventoryError::NotFound(id) if id == vps_id));
    assert!(
        h.secrets.resolve(&password_ref).is_err(),
        "the secret must be erased along with the row"
    );
}

#[tokio::test]
async fn cleanup_of_an_unreachable_box_that_now_answers_restores_reachable_instead_of_deleting() {
    let h = harness().await;
    // The box is actually live (the test server is running) — only the
    // stored status claims otherwise, simulating a stale flag from an
    // earlier transient failure.
    let password_ref = h
        .secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let vps_id = h
        .inventory
        .add_vps(NewVps {
            name: "box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: h.server.addr.port(),
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;
    h.inventory
        .set_status(vps_id, VpsStatus::Unreachable)
        .await
        .unwrap();

    let err = h
        .registry
        .invoke(Actor::Human, "vps.cleanup", json!({ "vps_id": vps_id }))
        .await
        .expect_err("a box that answers on re-probe must not be deleted");
    assert!(err.to_string().contains("reachable"), "{err}");

    let row = h.inventory.get_vps(vps_id).await.unwrap();
    assert_eq!(row.status, VpsStatus::Reachable);
}

#[tokio::test]
async fn cleanup_of_a_box_that_stays_unreachable_deletes_it() {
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
    let registry = Registry::new(inventory.clone(), secrets.clone(), Arc::new(NoopJobs));
    remotease_platform_caps::register(&registry);
    register(&registry);

    let dead_port = {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        l.local_addr().unwrap().port()
    };
    let vps_id = inventory
        .add_vps(NewVps {
            name: "gone".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: dead_port,
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: Some(password_ref.clone()),
            external_id: None,
        })
        .await
        .unwrap()
        .id;
    inventory
        .set_status(vps_id, VpsStatus::Unreachable)
        .await
        .unwrap();

    registry
        .invoke(Actor::Human, "vps.cleanup", json!({ "vps_id": vps_id }))
        .await
        .unwrap();

    let err = inventory.get_vps(vps_id).await.unwrap_err();
    assert!(matches!(err, remotease_inventory::InventoryError::NotFound(id) if id == vps_id));
    assert!(secrets.resolve(&password_ref).is_err());
}

#[tokio::test]
async fn vps_list_returns_all_rows_with_refs_only() {
    let h = harness().await;
    let password_ref = h
        .secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let a = h
        .inventory
        .add_vps(NewVps {
            name: "alpha".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            ssh_port: 22,
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap();
    let b = h
        .inventory
        .add_vps(NewVps {
            name: "beta".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            ssh_port: 2222,
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: None,
            external_id: None,
        })
        .await
        .unwrap();

    let out = h
        .registry
        .invoke(Actor::Human, "vps.list", json!({}))
        .await
        .unwrap();

    // Rows carry refs + display fields — never the stored material.
    assert!(!out.to_string().contains(ROOT_PASSWORD));
    let rows = out["vps"].as_array().expect("vps array in output");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], json!(a.id));
    assert_eq!(rows[0]["name"], json!("alpha"));
    assert_eq!(rows[0]["ip"], json!("10.0.0.1"));
    assert_eq!(rows[0]["status"], json!("imported"));
    assert_eq!(rows[1]["id"], json!(b.id));
    assert_eq!(rows[1]["ssh_port"], json!(2222));
}

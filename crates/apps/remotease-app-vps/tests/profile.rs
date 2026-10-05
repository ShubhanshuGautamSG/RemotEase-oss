//! Task 10 acceptance (profile): `vps.profile.write` renders an
//! Include-ready `~/.ssh/config.d/remotease-<name>` fragment and materializes
//! the private key under `~/.remotease/keys/` — mode `0o600` both — the one
//! sanctioned place key files exist.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use remotease_app_vps::ProfileWriteCapability;
use remotease_inventory::{Inventory, NewVps};
use remotease_registry::{Actor, NoopJobs, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use russh::keys::{Algorithm, PrivateKey};
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

fn key_pem() -> String {
    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .unwrap()
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap()
        .to_string()
}

struct Harness {
    _dir: TempDir,
    home: TempDir,
    registry: Registry,
    inventory: Inventory,
    secrets: Arc<SecretStore>,
}

async fn harness() -> Harness {
    let dir = tempdir().unwrap();
    let home = tempdir().unwrap();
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
    // The `sys.*` writes resolve `home` at the primitive layer now.
    remotease_platform_caps::register_with_home(&registry, Some(home.path().to_path_buf()));
    registry.register(Arc::new(ProfileWriteCapability::new()));
    Harness {
        _dir: dir,
        home,
        registry,
        inventory,
        secrets,
    }
}

async fn add_vps(h: &Harness, key_ref: Option<remotease_secrets::SecretRef>) -> i64 {
    h.inventory
        .add_vps(NewVps {
            name: "web-1".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
            ssh_port: 22,
            ssh_user: "deploy".to_string(),
            key_ref,
            password_ref: None,
            external_id: None,
        })
        .await
        .unwrap()
        .id
}

async fn write_profile(h: &Harness, input: Value) -> Value {
    h.registry
        .invoke(Actor::Human, "vps.profile.write", input)
        .await
        .unwrap()
}

#[cfg(unix)]
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn profile_write_emits_golden_block_and_key_with_perms() {
    let h = harness().await;
    let pem = key_pem();
    let key_ref = h.secrets.put(SecretKind::SshKey, pem.as_bytes()).unwrap();
    let vps_id = add_vps(&h, Some(key_ref)).await;

    let out = write_profile(&h, json!({ "vps_id": vps_id })).await;
    assert_eq!(out["host"], json!("remotease-web-1"));

    let conf = h.home.path().join(".ssh/config.d/remotease-web-1");
    let body = std::fs::read_to_string(&conf).unwrap();
    assert_eq!(body, include_str!("fixtures/profile.conf"));
    #[cfg(unix)]
    assert_eq!(mode(&conf), 0o600, "profile file must be owner-only");

    let key_path = h.home.path().join(".remotease/keys/remotease-web-1");
    assert_eq!(out["key_path"], json!(key_path.display().to_string()));
    assert_eq!(std::fs::read_to_string(&key_path).unwrap(), pem);
    #[cfg(unix)]
    assert_eq!(mode(&key_path), 0o600, "key file must be owner-only");
}

#[tokio::test]
async fn profile_write_with_alias_overrides_host_name() {
    let h = harness().await;
    let vps_id = add_vps(&h, None).await;

    let out = write_profile(&h, json!({ "vps_id": vps_id, "alias": "prod" })).await;
    assert_eq!(out["host"], json!("remotease-prod"));

    let conf = h.home.path().join(".ssh/config.d/remotease-prod");
    let body = std::fs::read_to_string(&conf).unwrap();
    assert!(body.contains("Host remotease-prod\n"));
    // No key on the row → no IdentityFile, no key materialization.
    assert!(!body.contains("IdentityFile"));
    assert!(
        !h.home
            .path()
            .join(".remotease/keys/remotease-prod")
            .exists()
    );
}

#[tokio::test]
async fn profile_write_without_key_omits_identity_file() {
    let h = harness().await;
    let vps_id = add_vps(&h, None).await;

    let out = write_profile(&h, json!({ "vps_id": vps_id })).await;
    assert_eq!(out["key_path"], json!(null));

    let conf = h.home.path().join(".ssh/config.d/remotease-web-1");
    let body = std::fs::read_to_string(&conf).unwrap();
    assert!(body.contains("Host remotease-web-1\n"));
    assert!(body.contains("HostName 203.0.113.10\n"));
    assert!(body.contains("User deploy\n"));
    assert!(body.contains("Port 22\n"));
    assert!(!body.contains("IdentityFile"));
}

#[tokio::test]
async fn profile_write_tightens_preexisting_loose_perms() {
    // A stale fragment or key file left at 0o644 must come out owner-only —
    // mode-on-create alone does not fix a pre-existing loose file.
    let h = harness().await;
    let pem = key_pem();
    let key_ref = h.secrets.put(SecretKind::SshKey, pem.as_bytes()).unwrap();
    let vps_id = add_vps(&h, Some(key_ref)).await;

    let conf = h.home.path().join(".ssh/config.d/remotease-web-1");
    let key_path = h.home.path().join(".remotease/keys/remotease-web-1");
    std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
    std::fs::create_dir_all(key_path.parent().unwrap()).unwrap();
    std::fs::write(&conf, "stale").unwrap();
    std::fs::write(&key_path, "stale").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    write_profile(&h, json!({ "vps_id": vps_id })).await;

    #[cfg(unix)]
    {
        assert_eq!(mode(&conf), 0o600, "fragment perms not tightened");
        assert_eq!(mode(&key_path), 0o600, "key perms not tightened");
    }
    assert_eq!(std::fs::read_to_string(&key_path).unwrap(), pem);
}

#[tokio::test]
async fn profile_write_sanitizes_hostile_names() {
    let h = harness().await;
    let vps_id = h
        .inventory
        .add_vps(NewVps {
            name: "evil/../x".to_string(),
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
        .id;

    let out = write_profile(&h, json!({ "vps_id": vps_id })).await;
    let host = out["host"].as_str().unwrap().to_string();
    // The hostile name can never escape config.d or inject a second Host line.
    assert!(!host.contains('/'));
    assert!(!host.contains(' '));
    let path = std::path::PathBuf::from(out["path"].as_str().unwrap());
    assert_eq!(path.parent().unwrap(), h.home.path().join(".ssh/config.d"));
    assert!(path.exists());
}

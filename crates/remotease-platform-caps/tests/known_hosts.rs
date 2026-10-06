//! M5 Task 1 acceptance: `ssh.known_hosts{vps_id} → {path}` — materialize a
//! box's pinned host key into the managed `keys/vps-<id>.known_hosts` file
//! spawned `ssh` processes pin against (`UserKnownHostsFile` +
//! `StrictHostKeyChecking=yes`). The probe→pin→write path is shared with
//! `ssh.forward` — one code path, identical OpenSSH line format — so a
//! shell and a forward can never disagree about what the pin looks like.

use std::net::{IpAddr, Ipv4Addr};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use remotease_inventory::{Inventory, NewVps};
use remotease_registry::{Actor, CapabilityError, NoopJobs, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const KEY_MATERIAL: &[u8] = b"KNOWN-HOSTS-TEST-PRIVATE-KEY-MATERIAL";
const TEST_HOST_FP: &str = "SHA256:testpin";
const TEST_HOST_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestHostKeyMaterial";

struct Harness {
    // Kept only for RAII — the tempdir holds remotease.db + secrets/.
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
    remotease_platform_caps::register_with_home(&registry, Some(home.path().to_path_buf()));
    Harness {
        _dir: dir,
        home,
        registry,
        inventory,
        secrets,
    }
}

/// A key-auth box whose host key is already pinned in inventory — the
/// cap must write the managed file without any network traffic.
async fn add_pinned_box(h: &Harness, ip: Ipv4Addr, ssh_port: u16) -> i64 {
    let key_ref = h.secrets.put(SecretKind::SshKey, KEY_MATERIAL).unwrap();
    let id = h
        .inventory
        .add_vps(NewVps {
            name: "pinned".to_string(),
            provider: None,
            ip: IpAddr::V4(ip),
            ssh_port,
            ssh_user: "deploy".to_string(),
            key_ref: Some(key_ref),
            password_ref: None,
            external_id: None,
        })
        .await
        .unwrap()
        .id;
    h.inventory
        .set_host_key(id, TEST_HOST_FP, Some(TEST_HOST_KEY))
        .await
        .unwrap();
    id
}

/// A password-auth box at `server` with no pinned host key — the cap must
/// pin it via a real probe before writing the file.
async fn add_unpinned_box(h: &Harness, server: &TestServer) -> i64 {
    let password_ref = h
        .secrets
        .put(SecretKind::Password, server.password.as_bytes())
        .unwrap();
    h.inventory
        .add_vps(NewVps {
            name: "unpinned".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: server.addr.port(),
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id
}

/// A box whose port answers nothing — the probe must fail (fast
/// connection-refused, never a timeout).
async fn add_dead_box(h: &Harness) -> i64 {
    let dead_port = {
        let l = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        port
    };
    let key_ref = h.secrets.put(SecretKind::SshKey, KEY_MATERIAL).unwrap();
    h.inventory
        .add_vps(NewVps {
            name: "dead".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: dead_port,
            ssh_user: "deploy".to_string(),
            key_ref: Some(key_ref),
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

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn managed_known_hosts(h: &Harness, vps_id: i64) -> PathBuf {
    h.home
        .path()
        .join(".remotease/keys")
        .join(format!("vps-{vps_id}.known_hosts"))
}

#[tokio::test]
async fn ssh_known_hosts_writes_pinned_key_under_managed_dir() {
    let h = harness().await;
    let vps_id = add_pinned_box(&h, Ipv4Addr::new(10, 0, 0, 7), 2222).await;

    let out = invoke(&h, "ssh.known_hosts", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    let path = PathBuf::from(out["path"].as_str().expect("path in reply"));
    assert_eq!(path, managed_known_hosts(&h, vps_id));

    // The file is the inventory-pinned key in OpenSSH form — `[host]:port`
    // bracketed for the non-default port — never a TOFU'd entry.
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("[10.0.0.7]:2222 {TEST_HOST_KEY}\n")
    );
    #[cfg(unix)]
    assert_eq!(file_mode(&path), 0o600);

    // A second call rewrites the same file — the path is stable.
    let again = invoke(&h, "ssh.known_hosts", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(again["path"], out["path"]);
}

#[tokio::test]
async fn ssh_known_hosts_uses_bare_authority_for_default_port() {
    let h = harness().await;
    let vps_id = add_pinned_box(&h, Ipv4Addr::new(10, 0, 0, 9), 22).await;

    invoke(&h, "ssh.known_hosts", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(managed_known_hosts(&h, vps_id)).unwrap(),
        format!("10.0.0.9 {TEST_HOST_KEY}\n")
    );
}

#[tokio::test]
async fn ssh_known_hosts_backfills_pin_via_probe() {
    let h = harness().await;
    let server = TestServer::start().await;
    let vps_id = add_unpinned_box(&h, &server).await;

    let out = invoke(&h, "ssh.known_hosts", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    let path = PathBuf::from(out["path"].as_str().expect("path in reply"));
    assert_eq!(path, managed_known_hosts(&h, vps_id));

    // The probe pinned the live host key into inventory and the file
    // carries exactly that key — same material `ssh.exec` verified.
    let row = h.inventory.get_vps(vps_id).await.unwrap();
    let host_key = row.host_key.expect("probe must backfill host_key");
    assert_eq!(
        row.host_key_fp.as_deref(),
        Some(server.host_key_fp.as_str())
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("[127.0.0.1]:{} {host_key}\n", server.addr.port())
    );
}

#[tokio::test]
async fn ssh_known_hosts_errors_on_unknown_and_unreachable_boxes() {
    let h = harness().await;

    let err = invoke(&h, "ssh.known_hosts", json!({ "vps_id": 999 }))
        .await
        .expect_err("unknown vps must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");

    // No pin and the probe cannot establish one — the cap fails rather
    // than writing a file with nothing (or worse, a wrong key) in it.
    let vps_id = add_dead_box(&h).await;
    let err = invoke(&h, "ssh.known_hosts", json!({ "vps_id": vps_id }))
        .await
        .expect_err("unreachable unpinned box must error");
    assert_eq!(err.code(), "internal", "got: {err}");
    assert!(
        err.to_string().contains("host key not pinned"),
        "error should name the missing pin: {err}"
    );
    assert!(
        !managed_known_hosts(&h, vps_id).exists(),
        "a failed pin must not leave a file behind"
    );
}

#[tokio::test]
async fn ssh_known_hosts_rejects_malformed_input() {
    let h = harness().await;
    for bad in [
        json!({}),
        json!({ "vps_id": "x" }),
        json!({ "vps_id": 0 }),
        json!({ "vps_id": -3 }),
        json!({ "vps_id": 1, "extra": 1 }),
    ] {
        let err = invoke(&h, "ssh.known_hosts", bad.clone())
            .await
            .expect_err(&format!("input {bad} must be rejected"));
        assert_eq!(err.code(), "invalid_input", "{bad}: got {err}");
    }
}

#[tokio::test]
async fn ssh_known_hosts_is_registered_with_unrestricted_flags() {
    let h = harness().await;
    for actor in [Actor::Human, Actor::Agent("shell-1".to_string())] {
        let meta = h
            .registry
            .list(&actor)
            .into_iter()
            .find(|m| m.name == "ssh.known_hosts")
            .unwrap_or_else(|| panic!("ssh.known_hosts must be registered for {actor}"));
        // Writing a managed file mutates nothing remote and returns
        // instantly — no destructive/long_running gate, and agent-driven
        // remote shells (an `Actor::Agent` caller through the registry)
        // must be able to pin a box's key.
        assert!(!meta.flags.destructive);
        assert!(!meta.flags.long_running);
        assert!(!meta.flags.human_only);
    }
}

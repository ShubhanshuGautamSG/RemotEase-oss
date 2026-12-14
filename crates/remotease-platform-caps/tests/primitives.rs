//! M2 Task 5 acceptance: the platform primitive capabilities plugins and
//! apps consume through the registry — `ssh.exec`/`ssh.probe` against the
//! in-process russh testserver, `secrets.put`/`secrets.new_key` as ref-only
//! round-trips, `inventory.vps.*` CRUD, and the `sys.*` managed-file writers
//! confined to `~/.remotease/` and `~/.ssh/`.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use remotease_inventory::{Inventory, NewVps, VpsStatus};
use remotease_registry::{Actor, CapabilityError, NoopJobs, Registry};
use remotease_secrets::{SecretKind, SecretRef, SecretStore};
use remotease_ssh::testserver::TestServer;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const ROOT_PASSWORD: &str = "primitives-test-root-password";

struct Harness {
    dir: TempDir,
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
        dir,
        home,
        registry,
        inventory,
        secrets,
    }
}

/// A vps row pointing at `server` with password auth stored as a ref.
async fn add_box(h: &Harness, server: &TestServer) -> i64 {
    let password_ref = h
        .secrets
        .put(SecretKind::Password, server.password.as_bytes())
        .unwrap();
    h.inventory
        .add_vps(NewVps {
            name: "box".to_string(),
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

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

/// Every file under `dir` must be free of the raw value bytes — DB, WAL,
/// and any log file. Plaintext at rest anywhere is a leak.
fn assert_value_absent(dir: &Path, needle: &str) {
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        for entry in std::fs::read_dir(&p).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                    "raw secret found at rest in {}",
                    path.display()
                );
            }
        }
    }
}

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn ssh_exec_runs_remote_command() {
    let h = harness().await;
    let server = TestServer::start().await;
    let vps_id = add_box(&h, &server).await;

    let out = invoke(
        &h,
        "ssh.exec",
        json!({ "vps_id": vps_id, "cmd": "echo hello-remotease" }),
    )
    .await
    .unwrap();
    assert_eq!(out["exit_code"], json!(0));
    assert_eq!(out["stdout"], json!("hello-remotease\n"));

    let out = invoke(&h, "ssh.exec", json!({ "vps_id": vps_id, "cmd": "false" }))
        .await
        .unwrap();
    assert_eq!(out["exit_code"], json!(1));

    // A non-allowlisted command surfaces its exit code/stderr, not an error.
    let out = invoke(
        &h,
        "ssh.exec",
        json!({ "vps_id": vps_id, "cmd": "rm -rf /" }),
    )
    .await
    .unwrap();
    assert_eq!(out["exit_code"], json!(127));
    assert!(out["stderr"].as_str().unwrap().contains("not allowed"));
}

#[tokio::test]
async fn ssh_exec_errors_on_unknown_vps() {
    let h = harness().await;
    let err = invoke(&h, "ssh.exec", json!({ "vps_id": 999, "cmd": "true" }))
        .await
        .expect_err("unknown vps must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");
}

#[tokio::test]
async fn ssh_probe_reports_reachable_and_pin() {
    let h = harness().await;
    let server = TestServer::start().await;
    let vps_id = add_box(&h, &server).await;

    let out = invoke(&h, "ssh.probe", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["reachable"], json!(true));
    assert_eq!(out["uname"], json!("Linux x86_64"));
    // First connect pinned the host key into inventory.
    assert_eq!(out["host_key_fp"], json!(server.host_key_fp));
}

#[tokio::test]
async fn ssh_probe_reports_unreachable_and_hard_fails_on_key_change() {
    let h = harness().await;
    // A port bound then released: nothing listens there.
    let dead_port = {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        l.local_addr().unwrap().port()
    };
    let password_ref = h
        .secrets
        .put(SecretKind::Password, ROOT_PASSWORD.as_bytes())
        .unwrap();
    let vps_id = h
        .inventory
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

    let out = invoke(&h, "ssh.probe", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["reachable"], json!(false));

    // Host-key change is a hard error, not `reachable: false` (MITM must
    // surface, never pass silently). Pin the row against server A, then
    // point it at server B's address — a different host key on the same
    // inventory entry.
    let server_a = TestServer::start().await;
    let vps_id = add_box(&h, &server_a).await;
    invoke(&h, "ssh.probe", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    let server_b = TestServer::start().await;
    assert_ne!(server_a.host_key_fp, server_b.host_key_fp);
    sqlx::query("UPDATE vps SET ssh_port = ? WHERE id = ?")
        .bind(i64::from(server_b.addr.port()))
        .bind(vps_id)
        .execute(h.inventory.pool())
        .await
        .unwrap();

    let err = invoke(&h, "ssh.probe", json!({ "vps_id": vps_id }))
        .await
        .expect_err("host-key change must hard-fail");
    assert!(
        err.to_string().contains("host key changed"),
        "expected host-key failure, got: {err}"
    );
}

#[tokio::test]
async fn secrets_put_returns_ref_and_never_echoes_value() {
    let h = harness().await;
    let secret = "super-secret-material-xyz";

    let out = invoke(
        &h,
        "secrets.put",
        json!({ "kind": "password", "value": secret }),
    )
    .await
    .unwrap();
    let r = out["ref"].as_str().expect("ref in output");
    assert!(r.starts_with("password:"), "opaque ref: {r}");
    // The material is not echoed back anywhere in the response.
    assert!(!out.to_string().contains(secret));

    // Round-trip: material comes back only through `resolve`.
    let resolved = h.secrets.resolve(&SecretRef(r.to_string())).unwrap();
    assert_eq!(&resolved[..], secret.as_bytes());

    // Nothing under the data dir holds the raw value — the age blob is the
    // only place material lives, and only ciphertext ever hits disk.
    assert_value_absent(h.dir.path(), secret);

    let out = invoke(&h, "secrets.put", json!({ "kind": "key", "value": secret }))
        .await
        .unwrap();
    assert!(out["ref"].as_str().unwrap().starts_with("ssh_key:"));

    let err = invoke(
        &h,
        "secrets.put",
        json!({ "kind": "bogus", "value": secret }),
    )
    .await
    .expect_err("unknown kind must be invalid input");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
}

#[tokio::test]
async fn secrets_new_key_stores_private_returns_public() {
    let h = harness().await;
    let out = invoke(&h, "secrets.new_key", json!({ "label": "deploy-web-1" }))
        .await
        .unwrap();

    let pubkey = out["public_key"].as_str().expect("public_key");
    assert!(pubkey.starts_with("ssh-ed25519 "), "pubkey: {pubkey}");
    assert!(pubkey.contains("deploy-web-1"), "label is the comment");

    let r = out["ref"].as_str().expect("ref");
    assert!(r.starts_with("ssh_key:"));
    let material = h.secrets.resolve(&SecretRef(r.to_string())).unwrap();
    let pem = String::from_utf8(material.to_vec()).unwrap();
    assert!(pem.contains("PRIVATE KEY"), "stored material is a key");
}

#[tokio::test]
async fn secrets_new_key_rejects_control_chars_in_label() {
    let h = harness().await;
    for label in [
        "deploy\nssh-rsa AAAA injected",
        "deploy\r\ninjected",
        "a\tb",
        "a\u{0}b",
        "a\u{7f}b",
    ] {
        let err = invoke(&h, "secrets.new_key", json!({ "label": label }))
            .await
            .expect_err(&format!("label {label:?} must be rejected"));
        assert_eq!(err.code(), "invalid_input", "label {label:?}: got {err}");
    }

    // The pubkey line a caller writes into authorized_keys can never carry
    // a second line.
    let out = invoke(&h, "secrets.new_key", json!({ "label": "deploy ok" }))
        .await
        .unwrap();
    let pubkey = out["public_key"].as_str().unwrap();
    assert_eq!(pubkey.lines().count(), 1, "single-line pubkey: {pubkey}");
}

#[tokio::test]
async fn inventory_vps_crud_round_trips() {
    let h = harness().await;

    let out = invoke(
        &h,
        "inventory.vps.add",
        json!({
            "name": "alpha",
            "provider": "hetzner",
            "ip": "10.0.0.7",
            "ssh_port": 2222,
            "ssh_user": "root",
        }),
    )
    .await
    .unwrap();
    assert_eq!(out["name"], json!("alpha"));
    assert_eq!(out["ip"], json!("10.0.0.7"));
    assert_eq!(out["ssh_port"], json!(2222));
    assert_eq!(out["status"], json!("imported"));
    let id = out["id"].as_i64().unwrap();

    let out = invoke(&h, "inventory.vps.get", json!({ "id": id }))
        .await
        .unwrap();
    assert_eq!(out["name"], json!("alpha"));

    let err = invoke(&h, "inventory.vps.get", json!({ "id": 4242 }))
        .await
        .expect_err("unknown row is NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");

    invoke(
        &h,
        "inventory.vps.set_status",
        json!({ "id": id, "status": "hardened" }),
    )
    .await
    .unwrap();
    let row = h.inventory.get_vps(id).await.unwrap();
    assert_eq!(row.status, VpsStatus::Hardened);

    let key_ref = h
        .secrets
        .put(SecretKind::SshKey, b"fake-key-material")
        .unwrap();
    invoke(
        &h,
        "inventory.vps.set_credentials",
        json!({ "id": id, "ssh_user": "deploy", "key_ref": key_ref.0 }),
    )
    .await
    .unwrap();
    let row = h.inventory.get_vps(id).await.unwrap();
    assert_eq!(row.ssh_user, "deploy");
    assert_eq!(
        row.key_ref.as_ref().map(|r| r.0.as_str()),
        Some(key_ref.0.as_str())
    );

    invoke(
        &h,
        "inventory.vps.set_host_key",
        json!({ "id": id, "fp": "SHA256:abc" }),
    )
    .await
    .unwrap();
    let row = h.inventory.get_vps(id).await.unwrap();
    assert_eq!(row.host_key_fp.as_deref(), Some("SHA256:abc"));
}

#[tokio::test]
async fn vps_delete_removes_the_row() {
    let h = harness().await;
    let added = invoke(
        &h,
        "inventory.vps.add",
        json!({ "name": "box-1", "ip": "10.0.0.1", "ssh_user": "root" }),
    )
    .await
    .unwrap();
    let id = added["id"].as_i64().unwrap();

    let deleted = invoke(&h, "inventory.vps.delete", json!({ "id": id }))
        .await
        .unwrap();
    assert_eq!(deleted["id"], id);

    let err = invoke(&h, "inventory.vps.get", json!({ "id": id }))
        .await
        .expect_err("deleted row must be gone");
    assert_eq!(err.code(), "not_found");
}

#[tokio::test]
async fn managed_file_write_confined_to_allowed_roots() {
    let h = harness().await;
    let content = base64::engine::general_purpose::STANDARD.encode("hello");

    // Pre-existing files outside the managed subdirs must be unreachable —
    // seeds that would be clobbered if the allowlist leaked.
    let ssh_dir = h.home.path().join(".ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    let authorized_keys = ssh_dir.join("authorized_keys");
    std::fs::write(&authorized_keys, b"ssh-ed25519 AAAA keepme").unwrap();
    let data_dir = h.home.path().join(".remotease");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db = data_dir.join("remotease.db");
    std::fs::write(&db, b"SQLITE-BYTES").unwrap();

    for bad in [
        "/etc/passwd",
        "../x",
        "a/../../b",
        "~/x",
        "~/../x",
        // The managed roots themselves and anything outside the managed
        // subdirs (`~/.remotease/keys/`, `~/.ssh/config.d/`).
        ".remotease",
        ".ssh",
        "~/.ssh",
        "~/.remotease",
        ".ssh/config.d",
        ".remotease/keys",
        ".remotease/notes/x",
        ".remotease/remotease.db",
        ".remotease/secrets.key",
        ".remotease/secrets/blob",
        ".ssh/authorized_keys",
        ".ssh/id_rsa",
        ".ssh/known_hosts",
        ".ssh/config",
        ".ssh/sshd_config.d/x",
        "~/.ssh/authorized_keys",
        "~/.remotease/remotease.db",
    ] {
        let err = invoke(
            &h,
            "sys.managed_file.write",
            json!({ "path": bad, "content_b64": content, "mode": "0600" }),
        )
        .await
        .expect_err(&format!("path {bad:?} must be rejected"));
        assert_eq!(err.code(), "invalid_input", "path {bad:?}: got {err}");
    }

    // Rejections happen before any I/O — the seeded files are untouched.
    assert_eq!(
        std::fs::read(&authorized_keys).unwrap(),
        b"ssh-ed25519 AAAA keepme"
    );
    assert_eq!(std::fs::read(&db).unwrap(), b"SQLITE-BYTES");

    // Bare relative path lands under ~/.remotease/.
    let out = invoke(
        &h,
        "sys.managed_file.write",
        json!({ "path": "keys/k1", "content_b64": content, "mode": "0600" }),
    )
    .await
    .unwrap();
    let path = PathBuf::from(out["path"].as_str().unwrap());
    assert_eq!(path, h.home.path().join(".remotease").join("keys/k1"));
    assert_eq!(std::fs::read(&path).unwrap(), b"hello");
    #[cfg(unix)]
    assert_eq!(file_mode(&path), 0o600);

    // An explicit `.ssh/…` path lands under ~/.ssh/.
    let out = invoke(
        &h,
        "sys.managed_file.write",
        json!({ "path": ".ssh/config.d/host", "content_b64": content, "mode": "0644" }),
    )
    .await
    .unwrap();
    let path = PathBuf::from(out["path"].as_str().unwrap());
    assert_eq!(path, h.home.path().join(".ssh/config.d/host"));

    // `.remotease/…` is also accepted verbatim inside the managed subdir.
    let out = invoke(
        &h,
        "sys.managed_file.write",
        json!({ "path": ".remotease/keys/explicit", "content_b64": content, "mode": "0600" }),
    )
    .await
    .unwrap();
    assert_eq!(
        PathBuf::from(out["path"].as_str().unwrap()),
        h.home.path().join(".remotease/keys/explicit")
    );

    // `~/.ssh/config.d/…` works with the tilde prefix too.
    let out = invoke(
        &h,
        "sys.managed_file.write",
        json!({ "path": "~/.ssh/config.d/host2", "content_b64": content, "mode": "0644" }),
    )
    .await
    .unwrap();
    assert_eq!(
        PathBuf::from(out["path"].as_str().unwrap()),
        h.home.path().join(".ssh/config.d/host2")
    );
}

#[tokio::test]
async fn keyfile_write_materializes_secret_host_side() {
    let h = harness().await;
    let r = h
        .secrets
        .put(SecretKind::SshKey, b"KEY-MATERIAL-BYTES")
        .unwrap();

    let out = invoke(
        &h,
        "sys.keyfile.write",
        json!({ "secret_ref": r.0, "name": "remotease-web-1" }),
    )
    .await
    .unwrap();
    let path = PathBuf::from(out["path"].as_str().unwrap());
    assert_eq!(path, h.home.path().join(".remotease/keys/remotease-web-1"));
    assert_eq!(std::fs::read(&path).unwrap(), b"KEY-MATERIAL-BYTES");
    #[cfg(unix)]
    assert_eq!(file_mode(&path), 0o600);

    // Unknown ref is an error; nothing is written.
    let err = invoke(
        &h,
        "sys.keyfile.write",
        json!({ "secret_ref": "ssh_key:nonexistent", "name": "nope" }),
    )
    .await
    .expect_err("unresolvable ref must error");
    assert!(!err.to_string().contains("KEY-MATERIAL"));
}

#[tokio::test]
async fn keyfile_write_rejects_dot_only_names() {
    let h = harness().await;
    let r = h
        .secrets
        .put(SecretKind::SshKey, b"KEY-MATERIAL-BYTES")
        .unwrap();

    // Dot-only names survive sanitization and resolve to a directory —
    // they must be InvalidInput, not a confusing internal EISDIR.
    for name in [".", "..", "...", "...."] {
        let err = invoke(
            &h,
            "sys.keyfile.write",
            json!({ "secret_ref": r.0, "name": name }),
        )
        .await
        .expect_err(&format!("name {name:?} must be rejected"));
        assert_eq!(err.code(), "invalid_input", "name {name:?}: got {err}");
    }

    // A name merely containing dots still writes a plain file.
    let out = invoke(
        &h,
        "sys.keyfile.write",
        json!({ "secret_ref": r.0, "name": "k.v1" }),
    )
    .await
    .unwrap();
    let path = PathBuf::from(out["path"].as_str().unwrap());
    assert_eq!(path, h.home.path().join(".remotease/keys/k.v1"));
    assert_eq!(std::fs::read(&path).unwrap(), b"KEY-MATERIAL-BYTES");
}

fn dev_install(vps_id: i64) -> Value {
    json!({
        "vps_id": vps_id,
        "flavor": "code-server",
        "version": "4.100.0",
        "remote_port": 8080,
        "workspace": "/srv/app",
        "status": "installed",
        "installed_at": "2026-10-04T00:00:00Z",
    })
}

#[tokio::test]
async fn inventory_dev_install_records_round_trip() {
    let h = harness().await;

    // Nothing installed yet: get is null, list is empty.
    let out = invoke(&h, "inventory.dev.get", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    assert_eq!(out["install"], Value::Null);
    let out = invoke(&h, "inventory.dev.list", json!({})).await.unwrap();
    assert_eq!(out["installs"], json!([]));

    let out = invoke(
        &h,
        "inventory.dev.set",
        json!({ "install": dev_install(7) }),
    )
    .await
    .unwrap();
    assert_eq!(out["install"]["vps_id"], json!(7));

    let mut second = dev_install(9);
    second["workspace"] = Value::Null;
    invoke(&h, "inventory.dev.set", json!({ "install": second }))
        .await
        .unwrap();

    let out = invoke(&h, "inventory.dev.get", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    assert_eq!(out["install"]["flavor"], json!("code-server"));
    assert_eq!(out["install"]["version"], json!("4.100.0"));
    assert_eq!(out["install"]["remote_port"], json!(8080));
    assert_eq!(out["install"]["workspace"], json!("/srv/app"));
    assert_eq!(out["install"]["status"], json!("installed"));

    let out = invoke(&h, "inventory.dev.list", json!({})).await.unwrap();
    let installs = out["installs"].as_array().unwrap();
    assert_eq!(installs.len(), 2);
    assert_eq!(installs[0]["vps_id"], json!(7));
    assert_eq!(installs[1]["vps_id"], json!(9));
    assert_eq!(installs[1]["workspace"], Value::Null);

    // Overwrite keeps one row per box.
    let mut updated = dev_install(7);
    updated["status"] = json!("failed");
    invoke(&h, "inventory.dev.set", json!({ "install": updated }))
        .await
        .unwrap();
    let out = invoke(&h, "inventory.dev.list", json!({})).await.unwrap();
    assert_eq!(out["installs"].as_array().unwrap().len(), 2);
    let out = invoke(&h, "inventory.dev.get", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    assert_eq!(out["install"]["status"], json!("failed"));

    let out = invoke(&h, "inventory.dev.remove", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    assert_eq!(out["removed"], json!(true));
    let out = invoke(&h, "inventory.dev.get", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    assert_eq!(out["install"], Value::Null);

    // Removing an absent key is a clean `removed: false`, not an error.
    let out = invoke(&h, "inventory.dev.remove", json!({ "vps_id": 4242 }))
        .await
        .unwrap();
    assert_eq!(out["removed"], json!(false));
}

#[tokio::test]
async fn inventory_dev_rejects_malformed_vps_id() {
    let h = harness().await;
    for bad in [json!("seven"), json!("7"), json!(7.5), json!(0), json!(-3)] {
        for cap in ["inventory.dev.get", "inventory.dev.remove"] {
            let err = invoke(&h, cap, json!({ "vps_id": bad }))
                .await
                .expect_err(&format!("vps_id {bad} must be rejected by {cap}"));
            assert_eq!(err.code(), "invalid_input", "{cap} {bad}: got {err}");
        }
    }

    let mut malformed = dev_install(0);
    malformed["vps_id"] = json!("x");
    let err = invoke(&h, "inventory.dev.set", json!({ "install": malformed }))
        .await
        .expect_err("non-integer vps_id must be rejected");
    assert_eq!(err.code(), "invalid_input", "got: {err}");

    let err = invoke(
        &h,
        "inventory.dev.set",
        json!({ "install": { "vps_id": 0, "flavor": "code-server", "version": "4", "remote_port": 8080, "status": "installed", "installed_at": "t" } }),
    )
    .await
    .expect_err("non-positive vps_id must be rejected");
    assert_eq!(err.code(), "invalid_input", "got: {err}");

    let err = invoke(&h, "inventory.dev.set", json!({}))
        .await
        .expect_err("missing install must be rejected");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
}

#[tokio::test]
async fn inventory_dev_list_is_scoped_to_dev() {
    let h = harness().await;
    // A row written under another app's kv scope is invisible to the dev
    // caps — scope isolation is the whole point of dedicated caps.
    h.inventory
        .kv("plugin:evil")
        .set("vps:1", &dev_install(1))
        .await
        .unwrap();

    let out = invoke(&h, "inventory.dev.list", json!({})).await.unwrap();
    assert_eq!(out["installs"], json!([]));
    let out = invoke(&h, "inventory.dev.get", json!({ "vps_id": 1 }))
        .await
        .unwrap();
    assert_eq!(out["install"], Value::Null);
}

#[tokio::test]
async fn caps_visible_in_registry_listing() {
    let h = harness().await;
    let names: Vec<String> = h
        .registry
        .list(&Actor::Human)
        .iter()
        .map(|m| m.name.clone())
        .collect();
    for expected in [
        "ssh.exec",
        "ssh.probe",
        "ssh.known_hosts",
        "secrets.put",
        "secrets.new_key",
        "inventory.vps.get",
        "inventory.vps.add",
        "inventory.vps.delete",
        "inventory.vps.set_status",
        "inventory.vps.set_credentials",
        "inventory.vps.set_host_key",
        "inventory.clis.get",
        "inventory.clis.set",
        "inventory.clis.merge_tool",
        "inventory.clis.remove",
        "inventory.clis.list",
        "sys.managed_file.write",
        "sys.keyfile.write",
    ] {
        assert!(names.iter().any(|n| n == expected), "missing {expected}");
    }
}

fn clis_record(vps_id: i64) -> Value {
    json!({
        "vps_id": vps_id,
        "tools": [
            { "name": "claude-code", "version": "1.2.3" },
            { "name": "gemini-cli", "version": null },
        ],
        "probed_at": "1700000000",
    })
}

#[tokio::test]
async fn inventory_clis_records_round_trip() {
    let h = harness().await;

    // Nothing probed yet: get is null, list is empty.
    let out = invoke(&h, "inventory.clis.get", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    assert_eq!(out["record"], Value::Null);
    let out = invoke(&h, "inventory.clis.list", json!({})).await.unwrap();
    assert_eq!(out["records"], json!([]));

    let out = invoke(
        &h,
        "inventory.clis.set",
        json!({ "record": clis_record(7) }),
    )
    .await
    .unwrap();
    assert_eq!(out["record"]["vps_id"], json!(7));

    let mut second = clis_record(9);
    second["tools"] = json!([]);
    invoke(&h, "inventory.clis.set", json!({ "record": second }))
        .await
        .unwrap();

    let out = invoke(&h, "inventory.clis.get", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    let tools = out["record"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], json!("claude-code"));
    assert_eq!(tools[0]["version"], json!("1.2.3"));
    // A tool installed without a parseable version records null.
    assert_eq!(tools[1]["version"], Value::Null);
    assert_eq!(out["record"]["probed_at"], json!("1700000000"));

    let out = invoke(&h, "inventory.clis.list", json!({})).await.unwrap();
    let records = out["records"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["vps_id"], json!(7));
    assert_eq!(records[1]["vps_id"], json!(9));
    assert_eq!(records[1]["tools"], json!([]));

    // Overwrite keeps one row per box.
    let mut updated = clis_record(7);
    updated["tools"] = json!([{ "name": "codex", "version": "0.5.0" }]);
    invoke(&h, "inventory.clis.set", json!({ "record": updated }))
        .await
        .unwrap();
    let out = invoke(&h, "inventory.clis.list", json!({})).await.unwrap();
    assert_eq!(out["records"].as_array().unwrap().len(), 2);
    let out = invoke(&h, "inventory.clis.get", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    let tools = out["record"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], json!("codex"));

    let out = invoke(&h, "inventory.clis.remove", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    assert_eq!(out["removed"], json!(true));
    let out = invoke(&h, "inventory.clis.get", json!({ "vps_id": 7 }))
        .await
        .unwrap();
    assert_eq!(out["record"], Value::Null);

    // Removing an absent key is a clean `removed: false`, not an error.
    let out = invoke(&h, "inventory.clis.remove", json!({ "vps_id": 4242 }))
        .await
        .unwrap();
    assert_eq!(out["removed"], json!(false));
}

#[tokio::test]
async fn inventory_clis_rejects_malformed_input() {
    let h = harness().await;
    for bad in [json!("seven"), json!("7"), json!(7.5), json!(0), json!(-3)] {
        for cap in ["inventory.clis.get", "inventory.clis.remove"] {
            let err = invoke(&h, cap, json!({ "vps_id": bad }))
                .await
                .expect_err(&format!("vps_id {bad} must be rejected by {cap}"));
            assert_eq!(err.code(), "invalid_input", "{cap} {bad}: got {err}");
        }
    }

    let mut malformed = clis_record(0);
    malformed["vps_id"] = json!("x");
    let err = invoke(&h, "inventory.clis.set", json!({ "record": malformed }))
        .await
        .expect_err("non-integer vps_id must be rejected");
    assert_eq!(err.code(), "invalid_input", "got: {err}");

    let err = invoke(
        &h,
        "inventory.clis.set",
        json!({ "record": { "vps_id": 0, "tools": [], "probed_at": "t" } }),
    )
    .await
    .expect_err("non-positive vps_id must be rejected");
    assert_eq!(err.code(), "invalid_input", "got: {err}");

    let err = invoke(&h, "inventory.clis.set", json!({}))
        .await
        .expect_err("missing record must be rejected");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
}

#[tokio::test]
async fn inventory_clis_list_is_scoped_to_clis() {
    let h = harness().await;
    // A row written under another app's kv scope is invisible to the
    // clis caps — scope isolation is the whole point of dedicated caps.
    h.inventory
        .kv("plugin:evil")
        .set("vps:1", &clis_record(1))
        .await
        .unwrap();

    let out = invoke(&h, "inventory.clis.list", json!({})).await.unwrap();
    assert_eq!(out["records"], json!([]));
    let out = invoke(&h, "inventory.clis.get", json!({ "vps_id": 1 }))
        .await
        .unwrap();
    assert_eq!(out["record"], Value::Null);
}

#[tokio::test]
async fn secrets_put_unlocks_passphrase_protected_key() {
    use russh::keys::{Algorithm, PrivateKey, ssh_key::LineEnding};
    let h = harness().await;
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let locked = key.encrypt(&mut rand::rng(), "hunter2").unwrap();
    let pem = locked.to_openssh(LineEnding::LF).unwrap().to_string();

    let wrong = invoke(
        &h,
        "secrets.put",
        json!({ "kind": "key", "value": pem, "passphrase": "nope" }),
    )
    .await
    .expect_err("wrong passphrase");
    assert_eq!(wrong.code(), "invalid_input");

    let out = invoke(
        &h,
        "secrets.put",
        json!({ "kind": "key", "value": pem, "passphrase": "hunter2" }),
    )
    .await
    .unwrap();
    let stored = h
        .secrets
        .resolve(&SecretRef(out["ref"].as_str().unwrap().to_string()))
        .unwrap();
    let stored = PrivateKey::from_openssh(&stored[..]).unwrap();
    assert!(!stored.is_encrypted());
    assert_eq!(stored.public_key(), key.public_key());
}

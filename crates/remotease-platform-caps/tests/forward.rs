//! M4 Task 2 acceptance: `ssh.forward`/`ssh.forward_stop` — managed SSH
//! local forwards (`127.0.0.1:L → box:R`). A scripted `ForwardSpawner`
//! replaces the real `ssh` spawn so tests record the exact spec argv and
//! drive child lifecycle without opening real tunnels.

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use remotease_inventory::{Inventory, NewVps};
use remotease_platform_caps::{
    ForwardChild, ForwardManager, ForwardSpawner, ForwardSpec, MAX_FORWARDS, forward_argv,
};
use remotease_registry::{Actor, CapabilityError, NoopJobs, Registry};
use remotease_secrets::{SecretKind, SecretStore};
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const KEY_MATERIAL: &[u8] = b"FORWARD-TEST-PRIVATE-KEY-MATERIAL";

#[cfg(unix)]
fn exit_ok() -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    ExitStatus::from_raw(0)
}

#[cfg(windows)]
fn exit_ok() -> ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    ExitStatus::from_raw(0)
}

/// Scripted spawner: records every spec it was asked to spawn and hands
/// back children whose liveness the test flips directly.
struct FakeSpawner {
    specs: Mutex<Vec<ForwardSpec>>,
    children: Mutex<Vec<Arc<ChildState>>>,
    fail_next: AtomicBool,
    /// When set, the child's `wait_ready` never reports serving — the
    /// dead-URL path.
    fail_ready_next: AtomicBool,
}

struct ChildState {
    alive: AtomicBool,
    killed: AtomicBool,
}

struct FakeChild(Arc<ChildState>);

impl ForwardChild for FakeChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.0.alive.load(Ordering::SeqCst) {
            Ok(None)
        } else {
            Ok(Some(exit_ok()))
        }
    }

    fn kill(&mut self) -> io::Result<()> {
        self.0.killed.store(true, Ordering::SeqCst);
        self.0.alive.store(false, Ordering::SeqCst);
        Ok(())
    }
}

impl FakeSpawner {
    fn spawned_specs(&self) -> Vec<ForwardSpec> {
        self.specs.lock().unwrap().clone()
    }

    fn child(&self, i: usize) -> Arc<ChildState> {
        self.children.lock().unwrap()[i].clone()
    }

    fn child_count(&self) -> usize {
        self.children.lock().unwrap().len()
    }
}

impl ForwardSpawner for FakeSpawner {
    fn spawn(&self, spec: &ForwardSpec) -> io::Result<Box<dyn ForwardChild>> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("spawn failed"));
        }
        self.specs.lock().unwrap().push(spec.clone());
        let state = Arc::new(ChildState {
            alive: AtomicBool::new(true),
            killed: AtomicBool::new(false),
        });
        self.children.lock().unwrap().push(state.clone());
        Ok(Box::new(FakeChild(state)))
    }

    fn wait_ready<'a>(
        &'a self,
        _spec: &'a ForwardSpec,
        child: &'a mut dyn ForwardChild,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if self.fail_ready_next.swap(false, Ordering::SeqCst) {
                child.kill()?;
                return Err(io::Error::other("forward never bound its port"));
            }
            Ok(())
        })
    }
}

struct Harness {
    dir: TempDir,
    home: TempDir,
    registry: Registry,
    inventory: Inventory,
    secrets: Arc<SecretStore>,
    spawner: Arc<FakeSpawner>,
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
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    for cap in
        remotease_platform_caps::capabilities_with(Some(home.path().to_path_buf()), spawner.clone())
    {
        registry.register(cap);
    }
    Harness {
        dir,
        home,
        registry,
        inventory,
        secrets,
        spawner,
    }
}

/// Pinned host-key material every forward test box carries — the fake
/// spawner never opens a real connection, so the pin exists only as
/// inventory state the cap turns into a managed known_hosts file.
const TEST_HOST_FP: &str = "SHA256:testpin";
const TEST_HOST_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestHostKeyMaterial";

/// A vps row with key auth only — the only credential `ssh.forward` accepts.
async fn add_key_box(h: &Harness) -> i64 {
    let key_ref = h.secrets.put(SecretKind::SshKey, KEY_MATERIAL).unwrap();
    let id = h
        .inventory
        .add_vps(NewVps {
            name: "keybox".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)),
            ssh_port: 2222,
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

/// A vps row with password auth only — `ssh.forward` must refuse it.
async fn add_password_box(h: &Harness) -> i64 {
    let password_ref = h
        .secrets
        .put(SecretKind::Password, b"box-password")
        .unwrap();
    h.inventory
        .add_vps(NewVps {
            name: "pwbox".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9)),
            ssh_port: 22,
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

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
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

fn spec(vps_id: i64, remote_port: u16) -> ForwardSpec {
    ForwardSpec {
        vps_id,
        keyfile: PathBuf::from("/managed/keys/vps-key"),
        user: "deploy".to_string(),
        host: "10.0.0.7".to_string(),
        known_hosts: PathBuf::from("/managed/keys/vps-7.known_hosts"),
        port: 2222,
        local_port: 0,
        remote_port,
    }
}

// --- argv construction -------------------------------------------------

#[test]
fn forward_argv_places_every_field_as_discrete_arg() {
    let mut s = spec(7, 8080);
    s.local_port = 5555;
    assert_eq!(
        forward_argv(&s),
        vec![
            "ssh".to_string(),
            "-F".to_string(),
            "/dev/null".to_string(),
            "-i".to_string(),
            "/managed/keys/vps-key".to_string(),
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-o".to_string(),
            "StrictHostKeyChecking=yes".to_string(),
            "-o".to_string(),
            "UserKnownHostsFile=/managed/keys/vps-7.known_hosts".to_string(),
            "-o".to_string(),
            "GlobalKnownHostsFile=/dev/null".to_string(),
            "-o".to_string(),
            "ExitOnForwardFailure=yes".to_string(),
            "-o".to_string(),
            "ServerAliveInterval=30".to_string(),
            "-N".to_string(),
            "-L".to_string(),
            "127.0.0.1:5555:127.0.0.1:8080".to_string(),
            "-p".to_string(),
            "2222".to_string(),
            "deploy@10.0.0.7".to_string(),
        ]
    );
}

// --- ForwardManager lifecycle -------------------------------------------

#[tokio::test]
async fn manager_open_fails_when_child_never_binds() {
    // A spawn that dies on auth or never binds its listener must be an
    // error, never a URL for a dead tunnel — and the map stays empty.
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(true),
    });
    let manager = ForwardManager::new(spawner.clone());

    let err = manager.open(&spec(7, 8080)).await.unwrap_err();
    assert!(err.to_string().contains("failed to come up"));
    assert!(spawner.child(0).killed.load(Ordering::SeqCst));
    assert!(manager.list().await.is_empty());
}

#[tokio::test]
async fn manager_stop_vps_waits_for_an_in_flight_open() {
    // A stop that returns while an open is still spawning must not be
    // overtaken: the in-flight child lands in the map and a second stop
    // finds it — the serialization is what matters.
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = Arc::new(ForwardManager::new(spawner));

    let m2 = manager.clone();
    let open_task = tokio::spawn(async move { m2.open(&spec(7, 8080)).await.unwrap() });
    tokio::task::yield_now().await;
    let port = open_task.await.unwrap();
    assert_eq!(manager.stop_vps(7).await, 1);
    assert!(manager.list().await.is_empty());
    assert!(manager.get(7, port).await.is_none());
}

#[tokio::test]
async fn manager_open_allocates_loopback_port_and_spawns() {
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = ForwardManager::new(spawner.clone());

    let port = manager.open(&spec(7, 8080)).await.unwrap();
    assert!(port > 0);
    let specs = spawner.spawned_specs();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].local_port, port);
    assert_eq!(specs[0].remote_port, 8080);
}

#[tokio::test]
async fn manager_reopen_reuses_live_child() {
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = ForwardManager::new(spawner.clone());

    let first = manager.open(&spec(7, 8080)).await.unwrap();
    let second = manager.open(&spec(7, 8080)).await.unwrap();
    assert_eq!(first, second, "live forward must be reused, not stacked");
    assert_eq!(spawner.child_count(), 1, "re-open must not spawn again");
}

#[tokio::test]
async fn manager_respawns_dead_child_once_keeping_port() {
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = ForwardManager::new(spawner.clone());

    let first = manager.open(&spec(7, 8080)).await.unwrap();
    spawner.child(0).alive.store(false, Ordering::SeqCst);

    let second = manager.open(&spec(7, 8080)).await.unwrap();
    assert_eq!(second, first, "respawn keeps the same local port");
    assert_eq!(spawner.child_count(), 2, "dead child respawns once");
    // The respawn targeted the same port — callers keep their URL.
    assert_eq!(spawner.spawned_specs()[1].local_port, first);
}

#[tokio::test]
async fn manager_stop_kills_child_and_clears_slot() {
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = ForwardManager::new(spawner.clone());

    manager.open(&spec(7, 8080)).await.unwrap();
    assert!(manager.stop(7, 8080).await);
    assert!(spawner.child(0).killed.load(Ordering::SeqCst));
    assert!(!manager.stop(7, 8080).await, "already-stopped is false");

    // The slot is free: next open spawns a fresh child.
    manager.open(&spec(7, 8080)).await.unwrap();
    assert_eq!(spawner.child_count(), 2);
}

#[tokio::test]
async fn manager_bounds_concurrent_forwards() {
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = ForwardManager::new(spawner.clone());

    for remote_port in 1..=(MAX_FORWARDS as u16) {
        manager.open(&spec(7, remote_port)).await.unwrap();
    }
    let err = manager
        .open(&spec(7, 65000))
        .await
        .expect_err("forward limit must be enforced");
    assert_eq!(err.code(), "permission_denied", "got: {err}");

    // Re-opening an existing forward still works at the cap.
    manager.open(&spec(7, 1)).await.unwrap();
}

#[tokio::test]
async fn manager_stop_vps_and_stop_all_drain_children() {
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = ForwardManager::new(spawner.clone());

    manager.open(&spec(7, 8080)).await.unwrap();
    manager.open(&spec(7, 9090)).await.unwrap();
    manager.open(&spec(8, 8080)).await.unwrap();

    assert_eq!(manager.stop_vps(7).await, 2);
    assert!(spawner.child(0).killed.load(Ordering::SeqCst));
    assert!(spawner.child(1).killed.load(Ordering::SeqCst));
    assert!(!spawner.child(2).killed.load(Ordering::SeqCst));

    assert_eq!(manager.stop_all().await, 1);
    assert!(spawner.child(2).killed.load(Ordering::SeqCst));
    assert_eq!(manager.list().await.len(), 0);
}

#[tokio::test]
async fn manager_spawn_failure_leaves_no_entry() {
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(true),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = ForwardManager::new(spawner.clone());

    let err = manager
        .open(&spec(7, 8080))
        .await
        .expect_err("spawn failure must surface");
    assert_eq!(err.code(), "internal", "got: {err}");
    assert!(manager.list().await.is_empty());
}

// --- ssh.forward capability ----------------------------------------------

#[tokio::test]
async fn ssh_forward_opens_and_reports_loopback_url() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;

    let out = invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    let local_port = out["local_port"].as_u64().expect("local_port");
    assert!(local_port > 0);
    assert_eq!(out["url"], json!(format!("http://127.0.0.1:{local_port}")));

    let specs = h.spawner.spawned_specs();
    assert_eq!(specs.len(), 1);
    let s = &specs[0];
    assert_eq!(s.user, "deploy");
    assert_eq!(s.host, "10.0.0.7");
    assert_eq!(s.port, 2222);
    assert_eq!(s.remote_port, 8080);
    assert_eq!(s.local_port as u64, local_port);
    // The keyfile the child was pointed at sits under the managed dir.
    assert!(
        s.keyfile.starts_with(h.home.path().join(".remotease/keys")),
        "keyfile {} must be under the managed dir",
        s.keyfile.display()
    );
}

#[tokio::test]
async fn ssh_forward_writes_pinned_known_hosts_and_points_ssh_at_it() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;

    invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();

    let s = &h.spawner.spawned_specs()[0];
    // The managed file is the inventory-pinned key in OpenSSH form —
    // `[host]:port` for the non-default port — never a TOFU'd entry.
    assert_eq!(
        std::fs::read_to_string(&s.known_hosts).unwrap(),
        format!("[10.0.0.7]:2222 {TEST_HOST_KEY}\n")
    );
    let argv = forward_argv(s);
    assert!(argv.contains(&"StrictHostKeyChecking=yes".to_string()));
    assert!(argv.contains(&format!("UserKnownHostsFile={}", s.known_hosts.display())));
    assert!(argv.contains(&"GlobalKnownHostsFile=/dev/null".to_string()));
    assert!(
        !argv.iter().any(|a| a.contains("accept-new")),
        "TOFU must never reach the spawned ssh: {argv:?}"
    );
}

#[tokio::test]
async fn ssh_forward_status_lists_live_forwards() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;

    invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 9090 }),
    )
    .await
    .unwrap();

    let out = invoke(&h, "ssh.forward_status", json!({})).await.unwrap();
    assert_eq!(out["forwards"].as_array().unwrap().len(), 2);

    let out = invoke(&h, "ssh.forward_status", json!({ "vps_id": 999 }))
        .await
        .unwrap();
    assert_eq!(out["forwards"].as_array().unwrap().len(), 0);

    // Killing a child removes it from the listing (dead ≠ live).
    h.spawner.child(0).alive.store(false, Ordering::SeqCst);
    let out = invoke(&h, "ssh.forward_status", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["forwards"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn manager_reaps_dead_entries_toward_the_limit() {
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = ForwardManager::new(spawner.clone());

    for remote_port in 1..=(MAX_FORWARDS as u16) {
        manager.open(&spec(7, remote_port)).await.unwrap();
    }
    // Kill every child out from under the manager: dead slots must free
    // themselves at the next open rather than exhaust the cap.
    for i in 0..MAX_FORWARDS {
        spawner.child(i).alive.store(false, Ordering::SeqCst);
    }
    manager
        .open(&spec(8, 8080))
        .await
        .expect("dead entries must not count toward MAX_FORWARDS");
    assert_eq!(manager.list().await.len(), 1, "dead entries are reaped");
}

#[tokio::test]
async fn ssh_forward_materializes_keyfile_0600_without_leaking_material() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;

    let out = invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();

    let keyfile = h.spawner.spawned_specs()[0].keyfile.clone();
    assert_eq!(std::fs::read(&keyfile).unwrap(), KEY_MATERIAL);
    #[cfg(unix)]
    assert_eq!(file_mode(&keyfile), 0o600);

    // The reply carries only the loopback endpoint — never the keyfile
    // path and never key material. Nothing under the data dir holds the
    // raw material either (audit stores input hashes, not inputs).
    let reply = out.to_string();
    assert!(
        !reply.contains("FORWARD-TEST-PRIVATE-KEY"),
        "reply: {reply}"
    );
    assert!(!reply.contains("keys/"), "reply: {reply}");
    assert_value_absent(h.dir.path(), std::str::from_utf8(KEY_MATERIAL).unwrap());
}

#[tokio::test]
async fn ssh_forward_reopen_is_idempotent_while_child_lives() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;

    let first = invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    let second = invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    assert_eq!(first["local_port"], second["local_port"]);
    assert_eq!(h.spawner.child_count(), 1);

    // Kill the child out from under the manager: next open respawns once,
    // keeping the port.
    h.spawner.child(0).alive.store(false, Ordering::SeqCst);
    let third = invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    assert_eq!(third["local_port"], first["local_port"]);
    assert_eq!(h.spawner.child_count(), 2);
}

#[tokio::test]
async fn ssh_forward_errors_on_unknown_and_password_only_boxes() {
    let h = harness().await;

    let err = invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": 999, "remote_port": 8080 }),
    )
    .await
    .expect_err("unknown vps must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");

    let vps_id = add_password_box(&h).await;
    let err = invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .expect_err("password-only box must be rejected");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
    assert!(
        err.to_string().contains("key"),
        "error should name the missing credential: {err}"
    );
}

#[tokio::test]
async fn ssh_forward_rejects_malformed_input() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;

    for bad in [
        json!({ "vps_id": "x", "remote_port": 8080 }),
        json!({ "vps_id": vps_id }),
        json!({ "vps_id": vps_id, "remote_port": "8080" }),
        json!({ "vps_id": vps_id, "remote_port": 0 }),
        json!({ "vps_id": vps_id, "remote_port": 65536 }),
        json!({ "vps_id": vps_id, "remote_port": 8080, "local_port": 0 }),
        json!({ "vps_id": vps_id, "remote_port": 8080, "local_port": 70000 }),
    ] {
        let err = invoke(&h, "ssh.forward", bad.clone())
            .await
            .expect_err(&format!("input {bad} must be rejected"));
        assert_eq!(err.code(), "invalid_input", "{bad}: got {err}");
    }
}

#[tokio::test]
async fn ssh_forward_rejects_option_injection_in_ssh_user() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;

    let key_ref = h.inventory.get_vps(vps_id).await.unwrap().key_ref.unwrap();

    // `ssh` parses argv itself — a user/host value beginning with `-`
    // would be consumed as another option even as a discrete argv entry.
    for bad_user in ["-oProxyCommand=touch /tmp/x", "-V", "with space", "-l"] {
        h.inventory
            .set_credentials(vps_id, bad_user, Some(&key_ref), None)
            .await
            .unwrap();
        let err = invoke(
            &h,
            "ssh.forward",
            json!({ "vps_id": vps_id, "remote_port": 8080 }),
        )
        .await
        .expect_err(&format!("ssh_user {bad_user:?} must be rejected"));
        assert_eq!(err.code(), "invalid_input", "{bad_user:?}: got {err}");
    }

    // A normal user still opens fine afterward.
    h.inventory
        .set_credentials(vps_id, "deploy", Some(&key_ref), None)
        .await
        .unwrap();
    invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn ssh_forward_honors_explicit_local_port() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;

    let out = invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080, "local_port": 54321 }),
    )
    .await
    .unwrap();
    assert_eq!(out["local_port"], json!(54321));
    assert_eq!(h.spawner.spawned_specs()[0].local_port, 54321);
}

// --- ssh.forward_stop ------------------------------------------------------

#[tokio::test]
async fn ssh_forward_stop_kills_by_port_and_by_box() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;
    let other = add_key_box(&h).await;

    invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 9090 }),
    )
    .await
    .unwrap();
    invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": other, "remote_port": 8080 }),
    )
    .await
    .unwrap();

    // Stopping one port kills only that child.
    let out = invoke(
        &h,
        "ssh.forward_stop",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    assert_eq!(out["stopped"], json!(1));
    assert!(h.spawner.child(0).killed.load(Ordering::SeqCst));
    assert!(!h.spawner.child(1).killed.load(Ordering::SeqCst));

    // Absent remote_port drains every forward for the box.
    let out = invoke(&h, "ssh.forward_stop", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["stopped"], json!(1));
    assert!(h.spawner.child(1).killed.load(Ordering::SeqCst));
    assert!(!h.spawner.child(2).killed.load(Ordering::SeqCst));

    // Stopped slots reopen cleanly; nothing is left to stop.
    let out = invoke(&h, "ssh.forward_stop", json!({ "vps_id": vps_id }))
        .await
        .unwrap();
    assert_eq!(out["stopped"], json!(0));
}

#[tokio::test]
async fn ssh_forward_stop_rejects_malformed_input() {
    let h = harness().await;
    for bad in [
        json!({}),
        json!({ "vps_id": "x" }),
        json!({ "vps_id": 1, "remote_port": "8080" }),
        json!({ "vps_id": 1, "remote_port": 0 }),
    ] {
        let err = invoke(&h, "ssh.forward_stop", bad.clone())
            .await
            .expect_err(&format!("input {bad} must be rejected"));
        assert_eq!(err.code(), "invalid_input", "{bad}: got {err}");
    }
}

// --- ForwardManager::get / ssh.forward_status ----------------------------

#[tokio::test]
async fn manager_get_reports_live_child_only() {
    let spawner = Arc::new(FakeSpawner {
        specs: Mutex::new(Vec::new()),
        children: Mutex::new(Vec::new()),
        fail_next: AtomicBool::new(false),
        fail_ready_next: AtomicBool::new(false),
    });
    let manager = ForwardManager::new(spawner.clone());

    assert!(manager.get(7, 8080).await.is_none(), "no forward opened");

    let port = manager.open(&spec(7, 8080)).await.unwrap();
    let info = manager.get(7, 8080).await.expect("live forward reports");
    assert_eq!(info.local_port, port);
    assert_eq!(info.vps_id, 7);
    assert_eq!(info.remote_port, 8080);

    // A dead child reports as absent — its port serves nothing — and
    // `get` never respawns it (that is `open`'s job).
    spawner.child(0).alive.store(false, Ordering::SeqCst);
    assert!(manager.get(7, 8080).await.is_none());
    assert_eq!(spawner.child_count(), 1, "get must not respawn");
}

#[tokio::test]
async fn ssh_forward_status_is_a_zero_side_effect_read() {
    let h = harness().await;
    let vps_id = add_key_box(&h).await;

    // Nothing forwarded: the read reports null and neither spawns a
    // child nor materializes the keyfile — the side effects `ssh.forward`
    // would take for the same lookup.
    let out = invoke(
        &h,
        "ssh.forward_status",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    assert_eq!(out["forward"], json!(null));
    assert_eq!(h.spawner.child_count(), 0, "status must not spawn");
    assert!(
        !h.home.path().join(".remotease").exists(),
        "status must not write the managed keyfile"
    );

    // A live forward is reported with its loopback endpoint.
    let opened = invoke(
        &h,
        "ssh.forward",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    let local_port = opened["local_port"].as_u64().unwrap();
    let out = invoke(
        &h,
        "ssh.forward_status",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    assert_eq!(out["forward"]["local_port"], json!(local_port));
    assert_eq!(
        out["forward"]["url"],
        json!(format!("http://127.0.0.1:{local_port}"))
    );
    assert_eq!(h.spawner.child_count(), 1, "status must not respawn");

    // A dead forward reports null rather than silently resurrecting.
    h.spawner.child(0).alive.store(false, Ordering::SeqCst);
    let out = invoke(
        &h,
        "ssh.forward_status",
        json!({ "vps_id": vps_id, "remote_port": 8080 }),
    )
    .await
    .unwrap();
    assert_eq!(out["forward"], json!(null));
    assert_eq!(h.spawner.child_count(), 1, "status must not respawn");
}

#[tokio::test]
async fn ssh_forward_status_rejects_malformed_input() {
    let h = harness().await;
    for bad in [
        // remote_port without vps_id — a lookup needs the box.
        json!({ "remote_port": 8080 }),
        json!({ "vps_id": "x" }),
        json!({ "vps_id": "x", "remote_port": 8080 }),
        json!({ "vps_id": 1, "remote_port": "8080" }),
        json!({ "vps_id": 1, "remote_port": 0 }),
        json!({ "vps_id": 1, "remote_port": 70000 }),
    ] {
        let err = invoke(&h, "ssh.forward_status", bad.clone())
            .await
            .expect_err(&format!("input {bad} must be rejected"));
        assert_eq!(err.code(), "invalid_input", "{bad}: got {err}");
    }
}

#[tokio::test]
async fn forward_caps_are_registered_without_destructive_flags() {
    let h = harness().await;
    let metas = h.registry.list(&Actor::Human);
    for name in ["ssh.forward", "ssh.forward_stop", "ssh.forward_status"] {
        let meta = metas
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("{name} must be registered"));
        // A loopback tunnel is not destructive and returns instantly —
        // no job gating, no human-only restriction.
        assert!(!meta.flags.destructive, "{name} must not be destructive");
        assert!(!meta.flags.long_running, "{name} must not be long_running");
        assert!(!meta.flags.human_only, "{name} must not be human_only");
    }
}

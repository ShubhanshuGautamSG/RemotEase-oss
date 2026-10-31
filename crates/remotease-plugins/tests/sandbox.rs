//! Sandbox hardening: hostile-plugin probes must come back as clean
//! errors, and the host must keep serving afterward.
//!
//! `hello-guest` carries the `test.*` probe capabilities; it is compiled
//! for `wasm32-wasip1` on demand via `cargo build --target wasm32-wasip1`.
//! Tests that need the artifact skip gracefully when the target is absent
//! (the environment blueprint provides it, so a skip on a provisioned
//! machine is a red flag).

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_plugin_abi::HostCallRequest;
use remotease_plugins::{GuestCtx, GuestServices, PlatformServices, PluginError, PluginHost};
use remotease_registry::{Actor, CapabilityError, NoopJobs, Registry};
use remotease_secrets::{SecretStore, SecretString};
use serde_json::{Value, json};

/// Build the fixture guest for wasm32-wasip1 and return its .wasm path.
/// `None` (with an eprintln) when the target or build is unavailable.
fn build_guest() -> Option<PathBuf> {
    let example = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/hello-guest");
    let target_dir = example.join("target");
    let artifact = target_dir
        .join("wasm32-wasip1")
        .join("debug")
        .join("hello_guest.wasm");

    let status = Command::new(env!("CARGO"))
        .arg("build")
        .arg("--manifest-path")
        .arg(example.join("Cargo.toml"))
        .arg("--target")
        .arg("wasm32-wasip1")
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--locked")
        .status()
        .ok()?;
    if !status.success() || !artifact.exists() {
        eprintln!("skipping: wasm32-wasip1 guest build unavailable");
        return None;
    }
    Some(artifact)
}

/// Records `log` lines verbatim so the truncation test can measure them;
/// every other host fn is a closed door.
#[derive(Default)]
struct RecordingServices {
    logged: Mutex<Vec<String>>,
}

#[async_trait]
impl GuestServices for RecordingServices {
    async fn cap_call(
        &self,
        _plugin_id: &str,
        req: HostCallRequest,
    ) -> Result<Value, CapabilityError> {
        Err(CapabilityError::NotFound(req.capability))
    }

    async fn kv_get(&self, _plugin_id: &str, _key: &str) -> Result<Option<Value>, CapabilityError> {
        Ok(None)
    }

    async fn kv_set(
        &self,
        _plugin_id: &str,
        _key: &str,
        _value: Value,
    ) -> Result<(), CapabilityError> {
        Ok(())
    }

    async fn kv_delete(&self, _plugin_id: &str, _key: &str) -> Result<(), CapabilityError> {
        Ok(())
    }

    async fn log(&self, _plugin_id: &str, line: &str) {
        self.logged.lock().unwrap().push(line.to_string());
    }

    async fn job_checkpoint(&self, _plugin_id: &str, _step: &str) -> Result<(), CapabilityError> {
        Ok(())
    }

    async fn job_submit(
        &self,
        _plugin_id: &str,
        _capability: &str,
        _input: Value,
        _requires_approval: bool,
    ) -> Result<i64, CapabilityError> {
        Err(CapabilityError::Internal(
            "no jobs in this test".to_string(),
        ))
    }
}

fn ctx(services: Arc<dyn GuestServices>) -> GuestCtx {
    GuestCtx {
        services,
        in_job: false,
    }
}

fn write_wasm(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut f = tempfile::Builder::new().suffix(".wasm").tempfile().unwrap();
    f.write_all(bytes).unwrap();
    f
}

/// A guest that can read host paths would return `Ok` with the contents —
/// an `Err` is the sandbox working.
#[tokio::test]
async fn filesystem_read_denied() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let host = PluginHost::new().expect("PluginHost::new");
    host.load(&wasm).await.expect("load hello-guest");
    let err = host
        .invoke(
            "hello",
            "test.fs_read",
            json!({}),
            ctx(Arc::new(RecordingServices::default())),
        )
        .await
        .expect_err("a guest must not read host paths");
    assert_eq!(err.code(), "internal");
    assert!(!err.to_string().contains("root:"));
}

/// Sockets are structurally absent: the `remotease` module plus a
/// no-preopens WASI view is all a guest gets, so `std::net` fails inside
/// the sandbox.
#[tokio::test]
async fn network_connect_denied() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let host = PluginHost::new().expect("PluginHost::new");
    host.load(&wasm).await.expect("load hello-guest");
    let err = host
        .invoke(
            "hello",
            "test.net_connect",
            json!({}),
            ctx(Arc::new(RecordingServices::default())),
        )
        .await
        .expect_err("a guest must not open sockets");
    assert_eq!(err.code(), "internal");
}

/// A module that imports a WASI socket call directly never instantiates:
/// the import is unbound, so linking fails before any guest code runs.
#[tokio::test]
async fn socket_import_never_links() {
    let wasm = wat::parse_str(
        r#"
        (module
          (import "wasi_snapshot_preview1" "sock_connect"
            (func $sock_connect (param i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (func (export "remotease_manifest") (result i64) (i64.const 0))
          (func (export "remotease_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "remotease_dealloc") (param i32 i32))
          (func (export "remotease_invoke") (param i64) (result i64) (i64.const 0)))
        "#,
    )
    .unwrap();
    let file = write_wasm(&wasm);
    let host = PluginHost::new().unwrap();
    let err = host
        .load(file.path())
        .await
        .expect_err("a socket import must not link");
    assert!(matches!(err, PluginError::Load(_)), "got {err:?}");
}

/// A 1 GiB reservation is four times the 256 MiB per-invoke cap — the
/// limiter denies the grow and the invoke reports an error. The host must
/// still serve the next call.
#[tokio::test]
async fn oversized_alloc_denied_and_host_survives() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let host = PluginHost::new().expect("PluginHost::new");
    host.load(&wasm).await.expect("load hello-guest");
    let err = host
        .invoke(
            "hello",
            "test.alloc_1g",
            json!({}),
            ctx(Arc::new(RecordingServices::default())),
        )
        .await
        .expect_err("a 1 GiB guest allocation must be capped");
    assert_eq!(err.code(), "internal");

    let out = host
        .invoke(
            "hello",
            "hello.greet",
            json!({ "name": "after" }),
            ctx(Arc::new(RecordingServices::default())),
        )
        .await
        .expect("invoke after capped alloc");
    assert_eq!(out, json!({ "greeting": "hello after" }));
}

/// Regression (also covered in `tests/host.rs`): an infinite loop burns
/// its fuel budget and traps.
#[tokio::test]
async fn fuel_cap_stops_spin_regression() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let host = PluginHost::new().expect("PluginHost::new");
    host.load(&wasm).await.expect("load hello-guest");
    let start = Instant::now();
    let err = host
        .invoke(
            "hello",
            "test.spin",
            json!({}),
            ctx(Arc::new(RecordingServices::default())),
        )
        .await
        .expect_err("infinite loop must be capped");
    assert_eq!(err.code(), "internal");
    assert!(
        start.elapsed().as_secs() < 10,
        "fuel cap should stop a spin well under 10s"
    );
}

/// `cap_call` honors the manifest's `required_caps` allowlist — a call for
/// an undeclared capability is `permission_denied` before it ever reaches
/// the registry.
#[tokio::test]
async fn undeclared_cap_call_denied() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("inventory.db"))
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
    let host = Arc::new(PluginHost::new().expect("PluginHost::new"));
    let handle = host.load(&wasm).await.expect("load hello-guest");
    let services = PlatformServices::new(
        registry,
        inventory,
        handle.manifest.clone(),
        host.clone(),
        Arc::new(NoopJobs),
    )
    .bind(Actor::Agent("test".to_string()), None);

    let err = host
        .invoke(
            "hello",
            "test.undeclared_call",
            json!({}),
            GuestCtx {
                services,
                in_job: false,
            },
        )
        .await
        .expect_err("cap_call outside required_caps must be denied");
    assert_eq!(err.code(), "permission_denied", "got {err:?}");
}

/// A guest may spray an arbitrarily long line into `log`; only the first
/// 4 KiB reaches the `GuestServices` impl — the rest is cut, never stored.
#[tokio::test]
async fn oversized_log_line_is_truncated() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let host = PluginHost::new().expect("PluginHost::new");
    host.load(&wasm).await.expect("load hello-guest");
    let services = Arc::new(RecordingServices::default());
    host.invoke("hello", "test.big_log", json!({}), ctx(services.clone()))
        .await
        .expect("big_log invoke");

    let logged = services.logged.lock().unwrap();
    assert_eq!(logged.len(), 1);
    assert_eq!(
        logged[0].len(),
        4096,
        "log line must be clamped to 4 KiB, got {} bytes",
        logged[0].len()
    );
    assert!(
        logged[0].chars().all(|c| c == 'x'),
        "the stored line is a prefix of the guest's input, not raw"
    );
}

//! Host-side tests against a real wasm artifact.
//!
//! `hello-guest` is compiled for `wasm32-wasip1` on demand via
//! `cargo build --target wasm32-wasip1`. If the target is absent the tests
//! skip gracefully (eprintln + early return) — the environment blueprint
//! provides the target, so a skip on a provisioned machine is a red flag.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use remotease_plugin_abi::{self as abi, HostCallRequest, JobSubmitRequest};
use remotease_plugins::{GuestCtx, GuestServices, PluginError, PluginHandle, PluginHost};
use remotease_registry::CapabilityError;
use serde_json::{Value, json};

/// Build the fixture guest for wasm32-wasip1 and return its .wasm path.
/// Returns `None` (with an eprintln) when the target or build is
/// unavailable so host-less environments skip rather than fail.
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

fn guest_ctx(services: Arc<dyn GuestServices>, in_job: bool) -> GuestCtx {
    GuestCtx { services, in_job }
}

#[derive(Default)]
struct StubServices {
    kv: Mutex<HashMap<(String, String), Value>>,
    logged: Mutex<Vec<String>>,
    checkpoints: Mutex<Vec<String>>,
    jobs: Mutex<Vec<JobSubmitRequest>>,
}

#[async_trait]
impl GuestServices for StubServices {
    async fn cap_call(
        &self,
        _plugin_id: &str,
        req: HostCallRequest,
    ) -> Result<Value, CapabilityError> {
        if req.capability == "platform.echo" {
            Ok(json!({ "echoed": req.input }))
        } else {
            Err(CapabilityError::NotFound(req.capability))
        }
    }

    async fn kv_get(&self, plugin_id: &str, key: &str) -> Result<Option<Value>, CapabilityError> {
        Ok(self
            .kv
            .lock()
            .unwrap()
            .get(&(plugin_id.to_string(), key.to_string()))
            .cloned())
    }

    async fn kv_set(
        &self,
        plugin_id: &str,
        key: &str,
        value: Value,
    ) -> Result<(), CapabilityError> {
        self.kv
            .lock()
            .unwrap()
            .insert((plugin_id.to_string(), key.to_string()), value);
        Ok(())
    }

    async fn kv_delete(&self, plugin_id: &str, key: &str) -> Result<(), CapabilityError> {
        self.kv
            .lock()
            .unwrap()
            .remove(&(plugin_id.to_string(), key.to_string()));
        Ok(())
    }

    async fn log(&self, plugin_id: &str, line: &str) {
        self.logged
            .lock()
            .unwrap()
            .push(format!("{plugin_id}: {line}"));
    }

    async fn job_checkpoint(&self, _plugin_id: &str, step: &str) -> Result<(), CapabilityError> {
        self.checkpoints.lock().unwrap().push(step.to_string());
        Ok(())
    }

    async fn job_submit(
        &self,
        _plugin_id: &str,
        capability: &str,
        input: Value,
        requires_approval: bool,
    ) -> Result<i64, CapabilityError> {
        self.jobs.lock().unwrap().push(JobSubmitRequest {
            capability: capability.to_string(),
            input,
            requires_approval,
        });
        Ok(42)
    }
}

async fn loaded() -> Option<(PluginHost, PluginHandle, Arc<StubServices>)> {
    let wasm = build_guest()?;
    let host = PluginHost::new().expect("PluginHost::new");
    let handle = host.load(&wasm).await.expect("load hello-guest");
    Some((host, handle, Arc::new(StubServices::default())))
}

#[tokio::test]
async fn hello_guest_registers_and_invokes() {
    let Some((host, handle, services)) = loaded().await else {
        return;
    };
    assert_eq!(handle.id, "hello");
    assert!(
        handle
            .manifest
            .capabilities
            .iter()
            .any(|c| c.name == "hello.greet")
    );

    let out = host
        .invoke(
            "hello",
            "hello.greet",
            json!({ "name": "x" }),
            guest_ctx(services, false),
        )
        .await
        .expect("invoke");
    assert_eq!(out, json!({ "greeting": "hello x" }));
}

#[tokio::test]
async fn trapping_guest_errors_not_panics() {
    let Some((host, _handle, services)) = loaded().await else {
        return;
    };
    let err = host
        .invoke(
            "hello",
            "test.panic",
            json!({}),
            guest_ctx(services.clone(), false),
        )
        .await
        .expect_err("panic must surface as an error");
    assert_eq!(err.code(), "internal");

    // The host is still usable — panic containment isn't a poison.
    let out = host
        .invoke(
            "hello",
            "hello.greet",
            json!({ "name": "after" }),
            guest_ctx(services.clone(), false),
        )
        .await
        .expect("invoke after trap");
    assert_eq!(out, json!({ "greeting": "hello after" }));
}

#[tokio::test]
async fn fuel_cap_stops_spin() {
    let Some((host, _handle, services)) = loaded().await else {
        return;
    };
    let start = Instant::now();
    let err = host
        .invoke("hello", "test.spin", json!({}), guest_ctx(services, false))
        .await
        .expect_err("infinite loop must be capped");
    assert_eq!(err.code(), "internal");
    assert!(
        start.elapsed().as_secs() < 10,
        "fuel cap should stop a spin well under 10s"
    );
}

fn write_wasm(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut f = tempfile::Builder::new().suffix(".wasm").tempfile().unwrap();
    f.write_all(bytes).unwrap();
    f
}

#[tokio::test]
async fn manifest_out_of_bounds_ptr_errors() {
    // remotease_manifest returns a packed pointer far beyond guest memory.
    let wasm = wat::parse_str(
        r#"
        (module
          (memory (export "memory") 1)
          (func (export "remotease_manifest") (result i64) (i64.const -1))
          (func (export "remotease_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "remotease_dealloc") (param i32 i32))
          (func (export "remotease_invoke") (param i64) (result i64) (i64.const 0)))
        "#,
    )
    .unwrap();
    let file = write_wasm(&wasm);
    let host = PluginHost::new().unwrap();
    let err = host.load(file.path()).await.expect_err("OOB manifest ptr");
    assert!(matches!(
        err,
        PluginError::Load(_) | PluginError::Manifest(_)
    ));
}

#[tokio::test]
async fn non_wasm_bytes_fail_load() {
    let file = write_wasm(b"definitely not a wasm module");
    let host = PluginHost::new().unwrap();
    let err = host.load(file.path()).await.expect_err("non-wasm bytes");
    assert!(matches!(err, PluginError::Load(_)));
}

#[tokio::test]
async fn module_missing_exports_fails_load() {
    let wasm = wat::parse_str(r#"(module (memory (export "memory") 1))"#).unwrap();
    let file = write_wasm(&wasm);
    let host = PluginHost::new().unwrap();
    let err = host.load(file.path()).await.expect_err("no exports");
    assert!(matches!(err, PluginError::Load(_)));
}

#[tokio::test]
async fn bad_abi_version_rejected() {
    // Manifest JSON with abi=2 embedded in a data segment; the manifest
    // export returns its packed pointer.
    let json = br#"{"abi":2,"id":"bad","name":"bad","version":"0.0.0","capabilities":[],"required_caps":[]}"#;
    let data: String = json.iter().map(|b| format!("\\{b:02x}")).collect();
    let packed = abi::pack(16, json.len() as u32) as i64;
    let wat = format!(
        r#"
        (module
          (memory (export "memory") 1)
          (data (i32.const 16) "{data}")
          (func (export "remotease_manifest") (result i64) (i64.const {packed}))
          (func (export "remotease_alloc") (param i32) (result i32) (i32.const 0))
          (func (export "remotease_dealloc") (param i32 i32))
          (func (export "remotease_invoke") (param i64) (result i64) (i64.const 0)))
        "#,
    );
    let wasm = wat::parse_str(&wat).unwrap();
    let file = write_wasm(&wasm);
    let host = PluginHost::new().unwrap();
    let err = host.load(file.path()).await.expect_err("abi mismatch");
    assert!(matches!(err, PluginError::BadAbi(2)), "got {err:?}");
}

#[tokio::test]
async fn host_functions_round_trip() {
    let Some((host, _handle, services)) = loaded().await else {
        return;
    };
    let out = host
        .invoke(
            "hello",
            "test.host_fns",
            json!({ "seed": 7 }),
            guest_ctx(services.clone(), false),
        )
        .await
        .expect("host fn round trip");
    assert_eq!(out["echoed"], json!({ "echoed": { "n": 1 } }));
    assert_eq!(out["kv"], json!({ "stored": { "seed": 7 } }));
    assert_eq!(
        services.logged.lock().unwrap().as_slice(),
        ["hello: hello from guest"]
    );
}

#[tokio::test]
async fn job_checkpoint_outside_job_errors() {
    let Some((host, _handle, services)) = loaded().await else {
        return;
    };
    let err = host
        .invoke(
            "hello",
            "test.checkpoint",
            json!({}),
            guest_ctx(services.clone(), false),
        )
        .await
        .expect_err("checkpoint outside a job must error, not panic");
    assert_eq!(err.code(), "internal");
    assert!(services.checkpoints.lock().unwrap().is_empty());
}

#[tokio::test]
async fn job_checkpoint_in_job_reaches_services() {
    let Some((host, _handle, services)) = loaded().await else {
        return;
    };
    let out = host
        .invoke(
            "hello",
            "test.checkpoint",
            json!({}),
            guest_ctx(services.clone(), true),
        )
        .await
        .expect("in-job checkpoint");
    assert_eq!(out, json!({ "ok": true }));
    assert_eq!(services.checkpoints.lock().unwrap().as_slice(), ["gate"]);
}

#[tokio::test]
async fn unknown_capability_is_not_found() {
    let Some((host, _handle, services)) = loaded().await else {
        return;
    };
    let err = host
        .invoke(
            "hello",
            "nope.missing",
            json!({}),
            guest_ctx(services, false),
        )
        .await
        .expect_err("unknown capability");
    assert_eq!(err.code(), "not_found");
}

//! `PlatformServices` / `PluginCapability` bridge tests.
//!
//! The `hello-guest` fixture is compiled for `wasm32-wasip1` on demand via
//! `cargo build --target wasm32-wasip1`; tests that need the real artifact
//! skip gracefully when the target is absent (the environment blueprint
//! provides it, so a skip on a provisioned machine is a red flag). The pure
//! `PlatformServices` tests run without wasm.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_plugin_abi::{HostCallRequest, PluginManifest};
use remotease_plugins::{GuestServices, PlatformServices, PluginCapability, PluginHost};
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobRun,
    NoopJobs, Registry, StepStatus,
};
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

async fn services(dir: &Path) -> (Registry, Inventory) {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let dir = dir.to_path_buf();
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    let registry = Registry::new(inventory.clone(), Arc::new(secrets), Arc::new(NoopJobs));
    (registry, inventory)
}

/// A native capability reporting the actor its `CallCtx` carried — the
/// probe proving `cap_call` forwards the *caller's* actor, not the
/// plugin's identity.
struct Whoami;

#[async_trait]
impl Capability for Whoami {
    fn name(&self) -> &str {
        "platform.whoami"
    }
    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!(true),
            output: json!(true),
        }
    }
    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }
    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({ "actor": ctx.actor.to_string() }))
    }
}

/// A services template for tests that never touch wasm: a synthetic
/// manifest carries the `cap_call` allowlist, and jobs/host are inert
/// stand-ins — `job_submit` is exercised in `tests/jobs.rs`.
fn bound(
    registry: Registry,
    inventory: Inventory,
    required_caps: &[&str],
) -> Arc<PlatformServices> {
    let manifest = PluginManifest {
        abi: remotease_plugin_abi::ABI_VERSION,
        id: "test".to_string(),
        name: "test".to_string(),
        version: "0.0.0".to_string(),
        capabilities: Vec::new(),
        required_caps: required_caps.iter().map(|s| s.to_string()).collect(),
    };
    let host = Arc::new(PluginHost::new().expect("PluginHost::new"));
    PlatformServices::new(registry, inventory, manifest, host, Arc::new(NoopJobs))
        .bind(Actor::Agent("test".to_string()), None)
}

#[tokio::test]
async fn cap_call_undeclared_capability_denied() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    reg.register(Arc::new(Whoami));
    let svc = bound(reg, inv, &["platform.whoami"]);

    // The plugin asked for a capability its manifest never declared.
    let err = svc
        .cap_call(
            "a",
            HostCallRequest {
                capability: "ssh.exec".to_string(),
                input: json!({}),
            },
        )
        .await
        .expect_err("undeclared cap_call must be denied");
    assert!(
        matches!(err, CapabilityError::PermissionDenied(_)),
        "expected PermissionDenied, got {err:?}"
    );
}

#[tokio::test]
async fn cap_call_declared_capability_carries_caller_actor() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    reg.register(Arc::new(Whoami));
    let svc = bound(reg, inv, &["platform.whoami"]);

    let out = svc
        .cap_call(
            "a",
            HostCallRequest {
                capability: "platform.whoami".to_string(),
                input: json!({}),
            },
        )
        .await
        .expect("declared cap_call");
    // A plugin is never an actor: the nested call ran as the caller.
    assert_eq!(out, json!({ "actor": "agent:test" }));
}

#[tokio::test]
async fn kv_is_isolated_per_plugin_id() {
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    let svc = bound(reg, inv.clone(), &[]);

    svc.kv_set("a", "k", json!({"mine": 1})).await.unwrap();
    svc.kv_set("b", "k", json!({"mine": 2})).await.unwrap();

    // Each plugin reads only its own row.
    assert_eq!(
        svc.kv_get("a", "k").await.unwrap(),
        Some(json!({"mine": 1}))
    );
    assert_eq!(
        svc.kv_get("b", "k").await.unwrap(),
        Some(json!({"mine": 2}))
    );
    assert_eq!(svc.kv_get("c", "k").await.unwrap(), None);

    // Rows land under the `plugin:<id>` app scope — nothing else can see them.
    assert_eq!(
        inv.kv("plugin:a").get::<Value>("k").await.unwrap(),
        Some(json!({"mine": 1}))
    );
    assert_eq!(inv.kv("a").get::<Value>("k").await.unwrap(), None);

    // Deletes are scoped the same way.
    svc.kv_delete("a", "k").await.unwrap();
    assert_eq!(svc.kv_get("a", "k").await.unwrap(), None);
    assert_eq!(
        svc.kv_get("b", "k").await.unwrap(),
        Some(json!({"mine": 2}))
    );
}

#[tokio::test]
async fn log_inside_job_reaches_job_log() {
    #[derive(Default)]
    struct RecordingJob {
        lines: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl JobRun for RecordingJob {
        async fn checkpoint(&self, _step: &str) -> Result<(), CapabilityError> {
            Ok(())
        }
        async fn log(&self, line: &str) -> Result<(), CapabilityError> {
            self.lines.lock().unwrap().push(line.to_string());
            Ok(())
        }
        async fn step(&self, _name: &str, _status: StepStatus) -> Result<(), CapabilityError> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;
    let job = Arc::new(RecordingJob::default());
    let host = Arc::new(PluginHost::new().expect("PluginHost::new"));
    let svc = PlatformServices::new(
        reg,
        inv,
        PluginManifest {
            abi: remotease_plugin_abi::ABI_VERSION,
            id: "test".to_string(),
            name: "test".to_string(),
            version: "0.0.0".to_string(),
            capabilities: Vec::new(),
            required_caps: Vec::new(),
        },
        host,
        Arc::new(NoopJobs),
    )
    .bind(Actor::Human, Some(job.clone()));

    svc.log("plug", "from the guest").await;
    assert_eq!(job.lines.lock().unwrap().as_slice(), ["from the guest"]);

    // checkpoint routes to the bound job…
    svc.job_checkpoint("plug", "gate")
        .await
        .expect("checkpoint");

    // …and outside a job it is an error, never a panic.
    let unbound = svc.bind(Actor::Human, None);
    let err = unbound
        .job_checkpoint("plug", "gate")
        .await
        .expect_err("checkpoint outside a job must error");
    assert!(matches!(err, CapabilityError::Internal(_)));
}

#[tokio::test]
async fn plugin_capability_through_registry_audits_caller_actor() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (reg, inv) = services(dir.path()).await;

    let host = Arc::new(PluginHost::new().expect("PluginHost::new"));
    let handle = host.load(&wasm).await.expect("load hello-guest");

    let services = Arc::new(PlatformServices::new(
        reg.clone(),
        inv.clone(),
        handle.manifest.clone(),
        Arc::clone(&host),
        Arc::new(NoopJobs),
    ));
    for cap in PluginCapability::adapters(&handle, &host, &services) {
        reg.register(cap);
    }

    let out = reg
        .invoke(
            Actor::Agent("test".to_string()),
            "hello.greet",
            json!({"name": "x"}),
        )
        .await
        .expect("plugin cap through the registry");
    assert_eq!(out, json!({ "greeting": "hello x" }));

    // The audit row carries the caller's actor — the plugin is an
    // implementation detail, never an identity.
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT actor, capability FROM audit ORDER BY id")
            .fetch_all(inv.pool())
            .await
            .unwrap();
    assert_eq!(
        rows,
        [("agent:test".to_string(), "hello.greet".to_string())]
    );
}

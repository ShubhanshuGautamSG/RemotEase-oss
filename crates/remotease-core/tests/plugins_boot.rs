//! Boot-time plugin loading (M2 Task 7): every `*.wasm` under
//! `<data_dir>/plugins` is loaded through the wasmtime host, its declared
//! capabilities registered as `PluginCapability` adapters, and its metadata
//! served on `GET /api/plugins`. A malformed `.wasm` in the same directory
//! logs and skips — it must never abort boot.
//!
//! `hello-guest` is compiled for `wasm32-wasip1` on demand via
//! `cargo build --target wasm32-wasip1`; the test skips gracefully when the
//! target is absent (the environment blueprint provides it, so a skip on a
//! provisioned machine is a red flag).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use remotease_inventory::{Inventory, PluginConsent, wasm_sha256};
use remotease_jobs::Jobs;
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, Registry,
};
use remotease_secrets::{SecretStore, SecretString};
use remotease_web::AppState;
use serde_json::{Value, json};

const TOKEN: &str = "plugins-boot-token";

/// Build the fixture guest for wasm32-wasip1 and return its .wasm path.
/// `None` (with an eprintln) when the target or build is unavailable.
fn build_guest() -> Option<PathBuf> {
    let example =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../remotease-plugins/examples/hello-guest");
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
        .status()
        .ok()?;
    if !status.success() || !artifact.exists() {
        eprintln!("skipping: wasm32-wasip1 guest build unavailable");
        return None;
    }
    Some(artifact)
}

#[tokio::test]
async fn plugin_dir_loads_at_boot_and_serves() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::copy(&wasm, plugins_dir.join("hello.wasm")).unwrap();
    // A malformed module must not abort boot — it is logged and skipped.
    std::fs::write(plugins_dir.join("broken.wasm"), b"definitely not wasm").unwrap();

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
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        dir.path().join("job-logs"),
    );
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());

    // hello-guest declares `required_caps` — it needs a consent grant
    // keyed on its bytes before the gate will activate it (M8).
    let consents = inventory.plugin_consents();
    consents
        .grant(&PluginConsent {
            plugin_id: "hello".to_string(),
            wasm_sha256: wasm_sha256(&plugins_dir.join("hello.wasm")).unwrap(),
            caps_json: "[\"platform.echo\"]".to_string(),
            granted_at: 1,
            granted_by: "human".to_string(),
            revoked: false,
        })
        .await
        .unwrap();

    // The boot step under test: scan + load + register.
    let infos =
        remotease_core::plugins::load_dir(&registry, &inventory, &jobs, &plugins_dir, &consents)
            .await;
    let hello = infos
        .iter()
        .find(|p| p.id == "hello")
        .expect("hello plugin loaded despite broken.wasm sibling");
    assert!(hello.capabilities.iter().any(|c| c == "hello.greet"));

    let state = AppState::new(registry, jobs.clone(), TOKEN.to_string())
        .with_plugins(std::sync::Arc::new(tokio::sync::RwLock::new(infos)));
    let app = remotease_web::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::new();

    // GET /api/plugins reports the loaded plugin's manifest metadata.
    let plugins: Vec<Value> = client
        .get(format!("http://{addr}/api/plugins"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hello = plugins
        .iter()
        .find(|p| p["id"] == json!("hello"))
        .expect("hello listed on /api/plugins");
    assert_eq!(hello["name"], json!("Hello Guest"));
    assert_eq!(hello["version"], json!("0.1.0"));
    assert!(
        hello["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("hello.greet")),
        "capabilities: {hello}"
    );

    // The plugin capability is a first-class citizen on the spine.
    let out: Value = client
        .post(format!("http://{addr}/api/cap/hello.greet"))
        .bearer_auth(TOKEN)
        .json(&json!({ "input": { "name": "boot" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(out, json!({ "greeting": "hello boot" }));

    let caps: Vec<Value> = client
        .get(format!("http://{addr}/api/capabilities"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        caps.iter().any(|c| c["name"] == json!("hello.greet")),
        "capabilities: {caps:?}"
    );

    // The invoke was audited like any other capability call.
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM audit WHERE capability = 'hello.greet'")
            .fetch_one(inventory.pool())
            .await
            .unwrap();
    assert!(count >= 1, "expected an audit row for hello.greet");
}

/// A minimal native capability for shadowing tests: registering it under
/// a name a plugin later declares must leave the native registration
/// serving — the plugin is skipped instead.
struct StubCapability {
    name: &'static str,
}

#[async_trait::async_trait]
impl Capability for StubCapability {
    fn name(&self) -> &'static str {
        self.name
    }
    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!({"type": "object"}),
        }
    }
    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }
    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({ "served_by": "native" }))
    }
}

/// The inventory/secrets/jobs/registry set every plugin test opens the
/// same way (mirrors `open_platform`).
async fn platform(dir: &Path) -> (Inventory, Jobs, Registry) {
    let inventory = Inventory::open(&dir.join("remotease.db")).await.unwrap();
    let secrets = Arc::new(
        SecretStore::open(&dir.join("secrets"), &SecretString::from("pw".to_owned())).unwrap(),
    );
    let jobs = Jobs::new(inventory.clone(), secrets.clone(), dir.join("job-logs"));
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    (inventory, jobs, registry)
}

/// A plugin that declares a capability name already registered natively
/// must not shadow it — `load_dir` skips the plugin and the native
/// registration keeps serving `cap_call` payloads.
#[tokio::test]
async fn plugin_cannot_shadow_native_capability() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::copy(&wasm, plugins_dir.join("hello.wasm")).unwrap();

    let (inventory, jobs, registry) = platform(dir.path()).await;
    registry.register(Arc::new(StubCapability {
        name: "hello.greet",
    }));

    // Consented bytes still must not shadow a native capability — the
    // dup-check runs before adapters register.
    let consents = inventory.plugin_consents();
    consents
        .grant(&PluginConsent {
            plugin_id: "hello".to_string(),
            wasm_sha256: wasm_sha256(&plugins_dir.join("hello.wasm")).unwrap(),
            caps_json: "[\"platform.echo\"]".to_string(),
            granted_at: 1,
            granted_by: "human".to_string(),
            revoked: false,
        })
        .await
        .unwrap();

    let infos =
        remotease_core::plugins::load_dir(&registry, &inventory, &jobs, &plugins_dir, &consents)
            .await;
    assert!(
        infos.iter().all(|p| p.id != "hello"),
        "a plugin shadowing a registered capability must be skipped: {infos:?}"
    );
    let out = registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "x" }))
        .await
        .unwrap();
    assert_eq!(out, json!({ "served_by": "native" }));
}

/// Installing the file that already lives at its install path must not
/// truncate it — `install <data_dir>/plugins/x.wasm` is a no-op that
/// still validates and reports the manifest.
#[tokio::test]
async fn install_from_inside_plugins_dir_does_not_truncate() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    let installed = plugins_dir.join("hello.wasm");
    std::fs::copy(&wasm, &installed).unwrap();
    let before = std::fs::read(&installed).unwrap();

    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let info = remotease_core::plugins::install(
        &plugins_dir,
        &installed,
        &HashSet::new(),
        &inventory.plugin_consents(),
    )
    .await
    .unwrap();
    // required_caps is non-empty and nothing was consented — install
    // reports awaiting, never activated.
    assert!(info.awaiting_consent && !info.consented);
    assert_eq!(info.id, "hello");
    assert_eq!(std::fs::read(&installed).unwrap(), before);
    assert!(!before.is_empty());
}

/// A file-name collision with different contents must fail loudly, never
/// silently overwrite the installed file.
#[tokio::test]
async fn install_refuses_filename_collision_with_different_contents() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    let dest = plugins_dir.join("app.wasm");
    std::fs::write(&dest, b"existing bytes").unwrap();

    let source = dir.path().join("downloads").join("app.wasm");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::copy(&wasm, &source).unwrap();

    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let err = remotease_core::plugins::install(
        &plugins_dir,
        &source,
        &HashSet::new(),
        &inventory.plugin_consents(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"existing bytes");
}

/// Validation must run against the already-installed set: a module whose
/// plugin id or capability names conflict with an installed plugin fails
/// at install time, not at the next boot's skipped-load.
#[tokio::test]
async fn install_detects_plugin_id_conflict_with_installed_plugins() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let consents = inventory.plugin_consents();
    remotease_core::plugins::install(&plugins_dir, &wasm, &HashSet::new(), &consents)
        .await
        .unwrap();

    // Same plugin id and declared capabilities, different bytes — a
    // trailing wasm custom section keeps the module valid.
    let mut variant = std::fs::read(&wasm).unwrap();
    variant.extend_from_slice(&[0x00, 0x02, 0x01, b'x']);
    let source = dir.path().join("hello-variant.wasm");
    std::fs::write(&source, &variant).unwrap();

    let err = remotease_core::plugins::install(&plugins_dir, &source, &HashSet::new(), &consents)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("already loaded"), "{err:#}");
    assert!(!plugins_dir.join("hello-variant.wasm").exists());
}

/// A declared capability name in the `reserved` set — the native names
/// boot registers — is refused at install, exactly like a plugin-vs-plugin
/// conflict.
#[tokio::test]
async fn install_refuses_reserved_capability_name() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let reserved: HashSet<String> = ["hello.greet".to_string()].into_iter().collect();

    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let err = remotease_core::plugins::install(
        &plugins_dir,
        &wasm,
        &reserved,
        &inventory.plugin_consents(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("hello.greet"), "{err}");
    assert!(!plugins_dir.join("hello_guest.wasm").exists());
}

//! Consent-gated plugin activation (M8 T1): a plugin declaring a non-empty
//! `required_caps` is manifest-evaluated at boot but NEVER activated until
//! a human grants consent keyed on `(plugin_id, wasm_sha256)`. Tampered
//! bytes fall back to awaiting-consent, and `plugin.revoke` unregisters
//! the plugin's capabilities without a restart.
//!
//! `hello-guest` (the shared fixture) declares `required_caps:
//! ["platform.echo"]`, so it exercises the gated path end to end.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use remotease_inventory::{Inventory, PluginConsent, wasm_sha256};
use remotease_jobs::Jobs;
use remotease_registry::{Actor, CapabilityError, Registry};
use remotease_secrets::{SecretStore, SecretString};
use serde_json::json;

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

/// Wire the plugin manager and `plugin.*` admin capabilities the way
/// `open_platform` does: admin caps register before plugins load so no
/// plugin may shadow them.
fn wire(
    registry: &Registry,
    inventory: &Inventory,
    jobs: &Jobs,
    plugins_dir: &Path,
) -> Arc<remotease_core::plugins::PluginManager> {
    let manager = Arc::new(remotease_core::plugins::PluginManager::new(
        registry.clone(),
        inventory.clone(),
        Arc::new(jobs.detached()),
        plugins_dir.to_path_buf(),
        inventory.plugin_consents(),
    ));
    for cap in remotease_platform_caps::plugin_admin::capabilities(manager.clone()) {
        registry.register(cap);
    }
    manager
}

fn plugin_row<'a>(list: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == json!(id))
        .unwrap_or_else(|| panic!("{id} in plugin.list: {list}"))
}

#[tokio::test]
async fn required_caps_plugin_awaits_consent_then_activates_on_grant() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::copy(&wasm, plugins_dir.join("hello.wasm")).unwrap();

    let (inventory, jobs, registry) = platform(dir.path()).await;
    let manager = wire(&registry, &inventory, &jobs, &plugins_dir);

    // Boot: the plugin is discovered and manifest-evaluated, but its
    // capabilities never register — it wants `platform.echo` and nobody
    // has consented to that reach.
    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").expect("hello seen");
    assert!(hello.awaiting_consent, "{hello:?}");
    assert!(!hello.consented);
    assert_eq!(hello.required_caps, ["platform.echo"]);
    assert!(hello.capabilities.iter().any(|c| c == "hello.greet"));

    let err = registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "x" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::NotFound(_)),
        "unconsented caps must not exist: {err}"
    );

    // plugin.list reports the awaiting row with the caps it wants.
    let out = registry
        .invoke(Actor::Human, "plugin.list", json!({}))
        .await
        .unwrap();
    let hello = plugin_row(&out, "hello");
    assert_eq!(hello["awaiting_consent"], json!(true));
    assert_eq!(hello["required_caps"], json!(["platform.echo"]));

    // `plugin.consent` is human_only — an agent actor must not grant
    // itself capabilities.
    let err = registry
        .invoke(
            Actor::Agent("mcp-1".to_string()),
            "plugin.consent",
            json!({ "plugin_id": "hello" }),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::PermissionDenied(_)),
        "agent consent must be denied: {err}"
    );

    // A human grants consent → the plugin activates without a restart.
    let out = registry
        .invoke(
            Actor::Human,
            "plugin.consent",
            json!({ "plugin_id": "hello" }),
        )
        .await
        .unwrap();
    assert_eq!(out["granted"], json!(true));
    let greet = registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "bob" }))
        .await
        .unwrap();
    assert_eq!(greet, json!({ "greeting": "hello bob" }));

    let out = registry
        .invoke(Actor::Human, "plugin.list", json!({}))
        .await
        .unwrap();
    let hello = plugin_row(&out, "hello");
    assert_eq!(hello["consented"], json!(true));
    assert_eq!(hello["awaiting_consent"], json!(false));

    // The grant is persisted: a fresh scan still sees the consent.
    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").unwrap();
    assert!(hello.consented && !hello.awaiting_consent, "{hello:?}");

    // `plugin.revoke` works for an agent actor too — and takes effect
    // without a restart: the capabilities unregister immediately.
    let out = registry
        .invoke(
            Actor::Agent("mcp-1".to_string()),
            "plugin.revoke",
            json!({ "plugin_id": "hello" }),
        )
        .await
        .unwrap();
    assert_eq!(out["revoked"], json!(true));
    let err = registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "x" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::NotFound(_)),
        "revoked caps must 404: {err}"
    );
    let out = registry
        .invoke(Actor::Human, "plugin.list", json!({}))
        .await
        .unwrap();
    assert_eq!(plugin_row(&out, "hello")["awaiting_consent"], json!(true));
}

#[tokio::test]
async fn consent_is_keyed_on_wasm_bytes_so_tampering_reverts_to_awaiting() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    let installed = plugins_dir.join("hello.wasm");
    std::fs::copy(&wasm, &installed).unwrap();

    let (inventory, jobs, registry) = platform(dir.path()).await;
    let manager = wire(&registry, &inventory, &jobs, &plugins_dir);

    // A consent row that matches the installed bytes activates the plugin.
    inventory
        .plugin_consents()
        .grant(&PluginConsent {
            plugin_id: "hello".to_string(),
            wasm_sha256: wasm_sha256(&installed).unwrap(),
            caps_json: "[\"platform.echo\"]".to_string(),
            granted_at: 1,
            granted_by: "human".to_string(),
            revoked: false,
        })
        .await
        .unwrap();
    manager.load_all().await;
    registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "x" }))
        .await
        .expect("consented plugin serves");

    // Tamper with the .wasm: a trailing custom section keeps the module
    // valid but changes the digest — the trust key no longer matches.
    let mut variant = std::fs::read(&installed).unwrap();
    variant.extend_from_slice(&[0x00, 0x02, 0x01, b'x']);
    std::fs::write(&installed, &variant).unwrap();

    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").unwrap();
    assert!(hello.awaiting_consent && !hello.consented, "{hello:?}");
    // The stale incarnation must be pulled — not left serving.
    let err = registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "x" }))
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::NotFound(_)), "{err}");

    // Re-consenting stores the NEW digest and activates again.
    registry
        .invoke(
            Actor::Human,
            "plugin.consent",
            json!({ "plugin_id": "hello" }),
        )
        .await
        .unwrap();
    registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "x" }))
        .await
        .expect("re-consented plugin serves");
    let row = inventory
        .plugin_consents()
        .get("hello")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.wasm_sha256, wasm_sha256(&installed).unwrap());
}

#[tokio::test]
async fn consent_and_revoke_on_unknown_plugin_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let (inventory, jobs, registry) = platform(dir.path()).await;
    wire(&registry, &inventory, &jobs, &plugins_dir)
        .load_all()
        .await;

    for name in ["plugin.consent", "plugin.revoke"] {
        let err = registry
            .invoke(Actor::Human, name, json!({ "plugin_id": "ghost" }))
            .await
            .unwrap_err();
        assert!(
            matches!(err, CapabilityError::NotFound(_)),
            "{name} on an unknown plugin: {err}"
        );
    }
}

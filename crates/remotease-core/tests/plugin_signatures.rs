//! Publisher signatures (M9 T2): a `<name>.wasm.sig` sidecar attests
//! author identity — ed25519 over `b"remotease-plugin-v1\0" ||
//! wasm_bytes`, verified against the user-managed `publishers` store.
//! The trust path fails closed: present-but-unverifiable sidecars mark
//! the plugin `signature_invalid` and deny it like a tombstone, and a
//! verified signature NEVER bypasses the consent gate.
//!
//! `hello-guest` (the shared fixture) declares `required_caps:
//! ["platform.echo"]`, so every test exercises the consent gate and
//! the signature layer together.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use remotease_inventory::{Inventory, PluginConsent, Publisher, wasm_sha256};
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

/// Install `wasm` into `plugins_dir` and sign it under `publisher` with
/// a fresh keypair. Returns `(signing_key, installed wasm path)`.
fn install_signed(wasm: &Path, plugins_dir: &Path, publisher: &str) -> PathBuf {
    std::fs::create_dir_all(plugins_dir).unwrap();
    let installed = plugins_dir.join("hello.wasm");
    std::fs::copy(wasm, &installed).unwrap();
    let key = remotease_core::plugins::keygen();
    remotease_core::plugins::sign_plugin_file(&installed, publisher, &key).unwrap();
    std::fs::write(
        plugins_dir.join(format!("{publisher}.key")),
        remotease_core::plugins::encode_pubkey(&key.verifying_key()),
    )
    .unwrap();
    installed
}

/// The pubkey `install_signed` stashed for `publisher`, for trust-add.
fn publisher_pubkey(plugins_dir: &Path, publisher: &str) -> String {
    std::fs::read_to_string(plugins_dir.join(format!("{publisher}.key")))
        .unwrap()
        .trim()
        .to_string()
}

async fn trust(inventory: &Inventory, name: &str, pubkey: &str) {
    inventory
        .publishers()
        .add(&Publisher {
            name: name.to_string(),
            pubkey: pubkey.to_string(),
            added_by: Some("human".to_string()),
            added_at: Some(1_700_000_000),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn signed_plugin_reports_verified_publisher_and_still_needs_consent() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let installed = install_signed(&wasm, &plugins_dir, "alice");

    let (inventory, jobs, registry) = platform(dir.path()).await;
    let manager = wire(&registry, &inventory, &jobs, &plugins_dir);
    trust(
        &inventory,
        "alice",
        &publisher_pubkey(&plugins_dir, "alice"),
    )
    .await;

    // A verified signature attests author identity only — the plugin
    // reports `verified_publisher` but still awaits a human grant for
    // its required_caps.
    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").expect("hello seen");
    assert_eq!(hello.verified_publisher.as_deref(), Some("alice"));
    assert!(!hello.signature_invalid, "{hello:?}");
    assert!(hello.awaiting_consent && !hello.consented, "{hello:?}");

    let out = registry
        .invoke(Actor::Human, "plugin.list", json!({}))
        .await
        .unwrap();
    let row = plugin_row(&out, "hello");
    assert_eq!(row["verified_publisher"], json!("alice"));
    assert_eq!(row["signature_invalid"], json!(false));

    // Consent activates it — the signature fields survive.
    registry
        .invoke(
            Actor::Human,
            "plugin.consent",
            json!({ "plugin_id": "hello", "wasm_sha256": wasm_sha256(&installed).unwrap() }),
        )
        .await
        .unwrap();
    registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "x" }))
        .await
        .expect("consented signed plugin serves");
    let list = registry
        .invoke(Actor::Human, "plugin.list", json!({}))
        .await
        .unwrap();
    let row = plugin_row(&list, "hello");
    assert_eq!(row["verified_publisher"], json!("alice"));
    assert_eq!(row["consented"], json!(true));
}

#[tokio::test]
async fn unsigned_plugin_has_no_publisher_and_normal_consent_rules() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::copy(&wasm, plugins_dir.join("hello.wasm")).unwrap();

    let (inventory, jobs, registry) = platform(dir.path()).await;
    let manager = wire(&registry, &inventory, &jobs, &plugins_dir);

    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").expect("hello seen");
    assert_eq!(hello.verified_publisher, None);
    assert!(!hello.signature_invalid);
    assert!(hello.awaiting_consent, "{hello:?}");
}

#[tokio::test]
async fn untrusted_publisher_is_signature_invalid_and_never_activates() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    // Signed by 'mallory' — never added to the trust store.
    install_signed(&wasm, &plugins_dir, "mallory");

    let (inventory, jobs, registry) = platform(dir.path()).await;
    let manager = wire(&registry, &inventory, &jobs, &plugins_dir);

    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").expect("hello seen");
    assert!(hello.signature_invalid, "{hello:?}");
    assert_eq!(hello.verified_publisher, None);
    assert!(
        !hello.awaiting_consent && !hello.consented,
        "denied, not awaiting: {hello:?}"
    );

    // Its capabilities never registered.
    let err = registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "x" }))
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::NotFound(_)), "{err}");

    // Consent cannot override the failed trust path.
    let err = registry
        .invoke(
            Actor::Human,
            "plugin.consent",
            json!({ "plugin_id": "hello" }),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, CapabilityError::InvalidInput(_)),
        "consent must refuse a signature-invalid plugin: {err}"
    );
}

#[tokio::test]
async fn tampered_bytes_and_garbage_sidecar_are_signature_invalid() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let installed = install_signed(&wasm, &plugins_dir, "alice");

    let (inventory, jobs, registry) = platform(dir.path()).await;
    let manager = wire(&registry, &inventory, &jobs, &plugins_dir);
    trust(
        &inventory,
        "alice",
        &publisher_pubkey(&plugins_dir, "alice"),
    )
    .await;

    // Tamper with the wasm bytes after signing — same filename, the
    // signature no longer covers the content.
    let mut variant = std::fs::read(&installed).unwrap();
    variant.extend_from_slice(&[0x00, 0x02, 0x01, b'x']);
    std::fs::write(&installed, &variant).unwrap();

    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").unwrap();
    assert!(hello.signature_invalid, "{hello:?}");
    assert_eq!(hello.verified_publisher, None);

    // An unparseable sidecar is invalid too — fail closed, not
    // warn-and-continue.
    std::fs::write(
        remotease_core::plugins::signature_path(&installed),
        "this is not a signature",
    )
    .unwrap();
    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").unwrap();
    assert!(hello.signature_invalid, "{hello:?}");

    // Removing the sidecar restores normal consent rules — unsigned,
    // not invalid.
    std::fs::remove_file(remotease_core::plugins::signature_path(&installed)).unwrap();
    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").unwrap();
    assert!(!hello.signature_invalid, "{hello:?}");
    assert_eq!(hello.verified_publisher, None);
    assert!(hello.awaiting_consent, "{hello:?}");
}

#[tokio::test]
async fn revoked_signed_plugin_stays_denied() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    install_signed(&wasm, &plugins_dir, "alice");

    let (inventory, jobs, registry) = platform(dir.path()).await;
    let manager = wire(&registry, &inventory, &jobs, &plugins_dir);
    trust(
        &inventory,
        "alice",
        &publisher_pubkey(&plugins_dir, "alice"),
    )
    .await;

    manager.load_all().await;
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
        .expect("signed + consented plugin serves");

    // Revoke tombstones it — a verified signature never bypasses the
    // consent gate, and a revoked tombstone denies a signed plugin.
    registry
        .invoke(
            Actor::Human,
            "plugin.revoke",
            json!({ "plugin_id": "hello" }),
        )
        .await
        .unwrap();
    let infos = manager.load_all().await;
    let hello = infos.iter().find(|p| p.id == "hello").unwrap();
    assert_eq!(hello.verified_publisher.as_deref(), Some("alice"));
    assert!(!hello.signature_invalid);
    assert!(hello.awaiting_consent, "{hello:?}");
    let err = registry
        .invoke(Actor::Human, "hello.greet", json!({ "name": "x" }))
        .await
        .unwrap_err();
    assert!(matches!(err, CapabilityError::NotFound(_)), "{err}");
}

#[tokio::test]
async fn install_carries_the_sig_sidecar() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    // Sign the source next to the .wasm, then install — the sidecar
    // travels so the installed plugin keeps its verified identity.
    let staging = dir.path().join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let source = staging.join("hello.wasm");
    std::fs::copy(&wasm, &source).unwrap();
    let key = remotease_core::plugins::keygen();
    remotease_core::plugins::sign_plugin_file(&source, "alice", &key).unwrap();

    let (inventory, _jobs, _registry) = platform(dir.path()).await;
    trust(
        &inventory,
        "alice",
        &remotease_core::plugins::encode_pubkey(&key.verifying_key()),
    )
    .await;

    let consents = inventory.plugin_consents();
    let info = remotease_core::plugins::install(
        &plugins_dir,
        &source,
        &std::collections::HashSet::new(),
        &consents,
    )
    .await
    .unwrap();
    assert_eq!(info.verified_publisher.as_deref(), Some("alice"));
    assert!(!info.signature_invalid);
    assert!(
        plugins_dir.join("hello.wasm.sig").exists(),
        "sidecar must travel with the module"
    );
}

#[test]
fn sign_refuses_publisher_names_that_cannot_parse() {
    // A `<publisher>:<sig>` sidecar splits on ':' — a blank, untrimmed,
    // or ':'-carrying name writes a file that can never verify, so the
    // signer refuses before producing it.
    let dir = tempfile::tempdir().unwrap();
    let wasm_path = dir.path().join("p.wasm");
    std::fs::write(&wasm_path, b"wasm bytes").unwrap();
    let key = remotease_core::plugins::keygen();

    for bad in ["", " ", " alice", "alice ", "a:b", ":x"] {
        let err = remotease_core::plugins::sign_plugin_file(&wasm_path, bad, &key).unwrap_err();
        assert!(
            !remotease_core::plugins::signature_path(&wasm_path).exists(),
            "no sidecar may be written for {bad:?}: {err}"
        );
    }

    // A clean name still signs.
    remotease_core::plugins::sign_plugin_file(&wasm_path, "alice", &key).unwrap();
    assert!(remotease_core::plugins::signature_path(&wasm_path).exists());
}

#[test]
fn key_file_is_never_overwritten() {
    // `plugins keygen --out` must never truncate an existing file —
    // that path may be a publisher's only signing key.
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("acme.key");
    let key = remotease_core::plugins::keygen();
    remotease_core::plugins::write_key_file(&key, &key_path).unwrap();
    let before = std::fs::read_to_string(&key_path).unwrap();

    let err =
        remotease_core::plugins::write_key_file(&remotease_core::plugins::keygen(), &key_path)
            .unwrap_err();
    assert!(
        err.to_string().contains("already exists"),
        "refusal should name the cause: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(&key_path).unwrap(),
        before,
        "existing key material survives the refused write"
    );
}

#[test]
#[cfg(unix)]
fn keyfile_stays_private_when_the_write_fails() {
    use std::os::unix::fs::PermissionsExt as _;
    const CHILD_ENV: &str = "REMOTEASE_TEST_KEYFILE_CHILD";
    if let Ok(path) = std::env::var(CHILD_ENV) {
        // Re-exec'd child running under `ulimit -f 0`: the payload
        // write cannot complete, so the file is abandoned at whatever
        // mode it was created with.
        remotease_core::plugins::write_key_file(
            &remotease_core::plugins::keygen(),
            Path::new(&path),
        )
        .unwrap_err();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("acme.key");
    // A key file must be private from creation — never merely chmod'd
    // after the secret lands. A write that fails partway (here: zero
    // file-size headroom, plus SIGXFSZ ignored so the error surfaces)
    // must not leave the seed group/world-readable on disk.
    Command::new("sh")
        .arg("-c")
        .arg(format!(
            "umask 0022; ulimit -f 0; trap '' XFSZ; \
             exec '{}' --exact keyfile_stays_private_when_the_write_fails",
            std::env::current_exe().unwrap().display()
        ))
        .env(CHILD_ENV, &key_path)
        // The child runs under `ulimit -f 0`: if it inherited a redirected
        // stdout (`cargo test > log`), libtest's own output would hit the
        // limit and kill it before it ever creates the key file.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o600,
        "an abandoned key file must still be owner-only: {mode:o}"
    );
}

#[tokio::test]
async fn signature_invalid_never_reports_consented() {
    // A plugin holding a consent row whose signature later fails —
    // here via trust removal — is denied like a tombstone, and EVERY
    // reporting path agrees it is not consented: `load_all`/`plugin.list`
    // already force consented=false; `scan_dir` and `install`'s
    // gated_info must match.
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let installed = install_signed(&wasm, &plugins_dir, "alice");

    let (inventory, jobs, registry) = platform(dir.path()).await;
    let manager = wire(&registry, &inventory, &jobs, &plugins_dir);
    trust(
        &inventory,
        "alice",
        &publisher_pubkey(&plugins_dir, "alice"),
    )
    .await;

    // A grant bound to the current bytes — the state "consented while
    // signature-invalid" the review caught.
    inventory
        .plugin_consents()
        .grant(&PluginConsent {
            plugin_id: "hello".to_string(),
            wasm_sha256: wasm_sha256(&installed).unwrap(),
            caps_json: serde_json::to_string(&["platform.echo"]).unwrap(),
            granted_at: 1_700_000_000,
            granted_by: "human".to_string(),
            revoked: false,
        })
        .await
        .unwrap();

    // Drop the publisher's trust: the signature can no longer verify.
    assert!(inventory.publishers().remove("alice").await.unwrap());

    for hello in manager.load_all().await {
        if hello.id == "hello" {
            assert!(hello.signature_invalid && !hello.consented, "{hello:?}");
        }
    }
    let hello = remotease_core::plugins::scan_dir(&plugins_dir, &inventory.plugin_consents())
        .await
        .into_iter()
        .find(|p| p.id == "hello")
        .expect("hello in scan_dir");
    assert!(hello.signature_invalid, "{hello:?}");
    assert!(
        !hello.consented,
        "scan_dir must agree a signature-invalid plugin is not consented: {hello:?}"
    );

    // `install` of the already-installed bytes reports through the same
    // gated_info path — it must agree too.
    let info = remotease_core::plugins::install(
        &plugins_dir,
        &installed,
        &std::collections::HashSet::new(),
        &inventory.plugin_consents(),
    )
    .await
    .unwrap();
    assert!(info.signature_invalid, "{info:?}");
    assert!(
        !info.consented,
        "install must agree a signature-invalid plugin is not consented: {info:?}"
    );
}

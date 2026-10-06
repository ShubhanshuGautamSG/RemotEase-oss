//! M12 Task 1: `remotease plugins trust add|list|remove` exercised end
//! to end — the real CLI binary against a temp data-dir, covering the
//! M9 verdict interaction the CLI surface deferred: removing a
//! publisher flips plugins it signed to `signature_invalid` on the next
//! `plugins list` rescan (the sidecar's publisher is no longer in the
//! trust store, so it fails closed like an untrusted claim).
//!
//! `hello-guest` is compiled for `wasm32-wasip1` on demand via
//! `cargo build --target wasm32-wasip1`; the signing test skips
//! gracefully when the target is absent.

use std::path::PathBuf;
use std::process::Stdio;

use remotease_inventory::Inventory;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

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

    let status = std::process::Command::new(env!("CARGO"))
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

/// Run the real `remotease` binary; HOME is redirected so nothing the
/// command touches escapes the tempdir.
async fn cli(dir: &TempDir, args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_remotease"))
        .arg("--data-dir")
        .arg(dir.path())
        .args(args)
        .env("HOME", dir.path())
        .env("REMOTEASE_HOME", dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("spawn remotease cli")
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn ok(out: &std::process::Output) {
    assert!(out.status.success(), "stderr: {}", stderr(out));
}

/// Parse the JSON payload a `--json` command prints — tracing may
/// interleave log lines on stdout, so anchor on the last `{` or `[`
/// at column 0 (pretty-printed nesting is indented).
fn json_value(out: &std::process::Output) -> Value {
    let text = stdout(out);
    let brace = text.rfind("\n{").map(|i| i + 1);
    let bracket = text.rfind("\n[").map(|i| i + 1);
    let start = match (brace, bracket) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => 0,
    };
    serde_json::from_str(&text[start..]).expect("output is JSON")
}

fn json_array(out: &std::process::Output) -> Vec<Value> {
    json_value(out)
        .as_array()
        .cloned()
        .expect("output is a JSON array")
}

/// `plugins list` row for `id` — the rescan every trust change is
/// verified through (each CLI run re-evaluates `.wasm.sig` sidecars
/// against the current trust store).
async fn plugins_list_row(dir: &TempDir, id: &str) -> Value {
    let out = cli(dir, &["plugins", "list", "--json"]).await;
    ok(&out);
    json_value(&out)["plugins"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|p| p["id"] == json!(id))
        .unwrap_or_else(|| panic!("{id} in plugins list"))
}

/// `plugins trust add` → the entry lands in the `publishers` store →
/// `plugins list` reports `verified_publisher`; `plugins trust remove`
/// → the same rescan flips the plugin back to `signature_invalid` —
/// denied like a tombstone, never consented.
#[tokio::test]
async fn trust_add_remove_round_trip_flips_signature_verdict() {
    let Some(wasm) = build_guest() else {
        return;
    };
    let dir = tempdir().unwrap();

    // keygen + sign through the real CLI — the same commands a
    // publisher runs.
    let key_path = dir.path().join("alice.key");
    let out = cli(
        &dir,
        &["plugins", "keygen", "--out", key_path.to_str().unwrap()],
    )
    .await;
    ok(&out);
    let pubkey = stdout(&out)
        .lines()
        .find_map(|l| l.strip_prefix("public key: "))
        .map(str::to_string)
        .expect("keygen prints the public key");

    // Sign a STAGED copy — never sign in place inside plugins/.
    let staging = dir.path().join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let staged = staging.join("hello.wasm");
    std::fs::copy(&wasm, &staged).unwrap();
    let out = cli(
        &dir,
        &[
            "plugins",
            "sign",
            staged.to_str().unwrap(),
            "--publisher",
            "alice",
            "--key",
            key_path.to_str().unwrap(),
        ],
    )
    .await;
    ok(&out);
    assert!(staging.join("hello.wasm.sig").exists());

    // Install carries the sidecar; 'alice' is not yet trusted, so the
    // signed plugin reports signature_invalid — a signed plugin under
    // an untrusted publisher fails closed.
    let out = cli(
        &dir,
        &["plugins", "install", staged.to_str().unwrap(), "--json"],
    )
    .await;
    ok(&out);
    let installed: Value = json_value(&out);
    assert_eq!(installed["id"], json!("hello"));
    assert_eq!(installed["signature_invalid"], json!(true));
    assert_eq!(installed["verified_publisher"], Value::Null);

    let hello = plugins_list_row(&dir, "hello").await;
    assert_eq!(hello["signature_invalid"], json!(true), "{hello}");
    assert_eq!(hello["verified_publisher"], Value::Null, "{hello}");

    // `trust add` — the row lands in the publishers table `trust list`
    // and the `plugin.publishers` capability both read.
    let out = cli(&dir, &["plugins", "trust", "add", "alice", &pubkey]).await;
    ok(&out);
    assert!(stderr(&out).contains("trusted publisher alice"));

    let out = cli(&dir, &["plugins", "trust", "list", "--json"]).await;
    ok(&out);
    let listed = json_array(&out);
    assert!(
        listed
            .iter()
            .any(|p| p["name"] == json!("alice") && p["pubkey"] == json!(pubkey)),
        "trust list: {listed:?}"
    );
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let rows = inventory.publishers().list().await.unwrap();
    assert!(
        rows.iter().any(|p| p.name == "alice" && p.pubkey == pubkey),
        "plugin.publishers store: {rows:?}"
    );

    // Rescan: the sidecar now verifies — author identity attested,
    // consent rules unchanged.
    let hello = plugins_list_row(&dir, "hello").await;
    assert_eq!(hello["verified_publisher"], json!("alice"), "{hello}");
    assert_eq!(hello["signature_invalid"], json!(false), "{hello}");
    assert_eq!(hello["awaiting_consent"], json!(true), "{hello}");

    // `trust remove` — the rescan flips the plugin back to
    // signature_invalid: denied like a tombstone, no publisher attested.
    let out = cli(&dir, &["plugins", "trust", "remove", "alice"]).await;
    ok(&out);
    assert!(stderr(&out).contains("removed alice"));
    let hello = plugins_list_row(&dir, "hello").await;
    assert_eq!(hello["signature_invalid"], json!(true), "{hello}");
    assert_eq!(hello["verified_publisher"], Value::Null, "{hello}");
    assert_eq!(hello["consented"], json!(false), "{hello}");
    assert_eq!(hello["awaiting_consent"], json!(false), "{hello}");

    // Removing an untrusted name is a clean no-op report, not an error.
    let out = cli(&dir, &["plugins", "trust", "remove", "alice"]).await;
    ok(&out);
    assert!(stderr(&out).contains("alice was not trusted"));
}

/// `trust add` refuses bad input before anything reaches the store:
/// an undecodable key or a name that cannot survive `<name>:<sig>`
/// splitting.
#[tokio::test]
async fn trust_add_refuses_invalid_key_and_name() {
    let dir = tempdir().unwrap();
    let valid_pubkey =
        remotease_core::plugins::encode_pubkey(&remotease_core::plugins::keygen().verifying_key());

    for args in [
        vec!["plugins", "trust", "add", "alice", "not-base64!!"],
        vec!["plugins", "trust", "add", "alice", "AAAA"],
        vec!["plugins", "trust", "add", "a:b", &valid_pubkey],
        vec!["plugins", "trust", "add", "", &valid_pubkey],
    ] {
        let out = cli(&dir, &args).await;
        assert!(
            !out.status.success(),
            "{args:?} must fail: {}",
            stdout(&out)
        );
    }

    let out = cli(&dir, &["plugins", "trust", "list", "--json"]).await;
    ok(&out);
    let listed = json_array(&out);
    assert!(
        listed.is_empty(),
        "refused adds must not reach the store: {listed:?}"
    );
}

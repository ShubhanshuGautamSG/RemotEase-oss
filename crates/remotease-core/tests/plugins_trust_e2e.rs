//! `plugins trust` end-to-end (M14 T1): the publisher trust store is the
//! gate that decides whether a `<name>.wasm.sig` sidecar means "verified
//! publisher" or `signature_invalid`. This drives the whole loop through
//! the real `remotease` binary — keygen → sign → trust add → verdict →
//! trust remove → verdict flips — against a temp data-dir, the way a
//! headless operator actually runs it.
//!
//! `hello-guest` is compiled for wasm32-wasip1 on demand via
//! `cargo build --target wasm32-wasip1`; the test skips gracefully when
//! the target is absent.

use std::path::PathBuf;
use std::process::Stdio;

use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::process::Command;

async fn build_guest() -> Option<PathBuf> {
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
        .await;
    let status = match status {
        Ok(s) => s,
        Err(_) => {
            eprintln!("skipping: cargo unavailable");
            return None;
        }
    };
    if !status.success() || !artifact.exists() {
        eprintln!("skipping: wasm32-wasip1 guest build unavailable");
        return None;
    }
    Some(artifact)
}

async fn cli(dir: &TempDir, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_remotease"))
        .arg("--data-dir")
        .arg(dir.path())
        .args(args)
        .env("HOME", dir.path())
        .env("REMOTEASE_HOME", dir.path())
        .env("NO_COLOR", "1")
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

/// `plugins list --local --json` → the single fixture plugin's row.
async fn plugin_row(dir: &TempDir) -> Value {
    let out = cli(dir, &["plugins", "list", "--local", "--json"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let v: Value = serde_json::from_str(&stdout(&out)).expect("plugins list --json parses");
    let plugins = v["plugins"].as_array().expect("plugins array");
    plugins
        .iter()
        .find(|p| p["wasm_sha256"].is_string() || p["id"].is_string())
        .cloned()
        .expect("the dropped-in fixture wasm appears in plugin.list")
}

#[tokio::test]
async fn plugins_trust_add_then_remove_flips_signature_verdict() {
    let Some(wasm) = build_guest().await else {
        return;
    };
    let dir = tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    tokio::fs::create_dir_all(&plugins_dir).await.unwrap();
    let wasm_dst = plugins_dir.join("hello.wasm");
    tokio::fs::copy(&wasm, &wasm_dst).await.unwrap();

    // keygen → sign as publisher "tester" — both via the CLI.
    let key_file = dir.path().join("tester.key");
    let out = cli(
        &dir,
        &[
            "plugins",
            "keygen",
            "--out",
            &key_file.display().to_string(),
        ],
    )
    .await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let pubkey = stdout(&out)
        .lines()
        .find_map(|l| l.strip_prefix("public key:"))
        .map(|s| s.trim().to_string())
        .expect("keygen prints 'public key: <b64>'");
    let out = cli(
        &dir,
        &[
            "plugins",
            "sign",
            &wasm_dst.display().to_string(),
            "--publisher",
            "tester",
            "--key",
            &key_file.display().to_string(),
        ],
    )
    .await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(wasm_dst.with_extension("wasm.sig").exists());

    // Before trust: signed by an unknown publisher → signature_invalid.
    let row = plugin_row(&dir).await;
    assert_eq!(row["signature_invalid"], json!(true), "untrusted: {row}");
    assert!(row["verified_publisher"].is_null(), "{row}");

    // trust add → verified_publisher reports "tester".
    let out = cli(&dir, &["plugins", "trust", "add", "tester", &pubkey]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let out = cli(&dir, &["plugins", "trust", "list", "--json"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let trusted: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(trusted.as_array().map(Vec::len), Some(1), "{trusted}");
    assert_eq!(trusted[0]["name"], json!("tester"));

    let row = plugin_row(&dir).await;
    assert_eq!(row["verified_publisher"], json!("tester"), "{row}");
    assert_eq!(row["signature_invalid"], json!(false), "{row}");

    // trust remove → the same sidecar now fails closed again.
    let out = cli(&dir, &["plugins", "trust", "remove", "tester", "-y"]).await;
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let row = plugin_row(&dir).await;
    assert_eq!(row["signature_invalid"], json!(true), "untrusted: {row}");
    assert!(row["verified_publisher"].is_null(), "{row}");
}

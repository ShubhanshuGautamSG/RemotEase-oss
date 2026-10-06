//! `scripts/plugin-index.sh` ↔ `verify_index` roundtrip — the release-time
//! catalog generator must emit the exact byte form the runtime verifier
//! accepts, or every catalog it ships is dead on arrival.
//!
//! Fixture keypairs only: the real release key lives in the
//! `REMOTEASE_RELEASE_KEY` secret. The script under test rebuilds the
//! PKCS8 DER openssl needs inside a mktemp dir, exactly as
//! `release-manifest.sh` does — no key material ever touches the repo.
//! Requires bash, openssl, and python3 (all release hosts have them).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::SigningKey;
use remotease_platform_caps::plugin_index::verify_index;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SEED: [u8; 32] = [7u8; 32];

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/plugin-index.sh")
        .canonicalize()
        .expect("scripts/plugin-index.sh must exist")
}

fn fixture_key() -> SigningKey {
    SigningKey::from_bytes(&SEED)
}

/// Lowercase hex without pulling in another dev-dep.
fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A two-entry catalog: `hello` with a publisher sig sidecar, `bare`
/// unsigned (no `.wasm.sig` at all).
fn write_catalog(dir: &Path) {
    fs::write(dir.join("hello.wasm"), b"fake wasm bytes for hello").unwrap();
    // Any well-formed <publisher>:<base64-64-bytes> line — the sidecar's
    // own publisher key is what verifies it at scan time, not this test.
    fs::write(
        dir.join("hello.wasm.sig"),
        format!("remotease:{}\n", B64.encode([9u8; 64])),
    )
    .unwrap();
    fs::write(dir.join("bare.wasm"), b"bare wasm bytes").unwrap();
    fs::write(
        dir.join("plugins-index.toml"),
        r#"
[[entries]]
id = "hello"
name = "Hello Guest"
version = "1.2.3"
publisher = "remotease"
wasm_url = "https://example.com/plugins/hello-1.2.3.wasm"
abi = 1
required_caps = ["ssh.exec"]
description = "Says hello"
homepage = "https://example.com/hello"

[[entries]]
id = "bare"
name = "Bare"
version = "0.1.0-rc.1+build.5"
publisher = "someone-else"
wasm_url = "https://example.com/plugins/bare-0.1.0.wasm"
abi = 1
description = "Ships unsigned"
"#,
    )
    .unwrap();
}

fn run_script(catalog: &Path) -> Output {
    Command::new("bash")
        .arg(script())
        .arg(catalog)
        .env("REMOTEASE_RELEASE_KEY", B64.encode(SEED))
        .output()
        .expect("failed to spawn plugin-index.sh")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn script_output_verifies_through_verify_index() {
    let tmp = tempfile::tempdir().unwrap();
    write_catalog(tmp.path());
    let out = run_script(tmp.path());
    assert!(out.status.success(), "{}", stderr(&out));

    let emitted = fs::read(tmp.path().join("plugins-index.json")).unwrap();
    let index = verify_index(&emitted, &fixture_key().verifying_key())
        .expect("script output must pass verify_index");

    assert!(index.signature.starts_with("release:"));
    assert_eq!(index.entries.len(), 2);

    // Entries are emitted sorted by id: bare < hello.
    let (bare, hello) = (&index.entries[0], &index.entries[1]);
    assert_eq!(bare.id, "bare");
    assert_eq!(hello.id, "hello");

    // wasm_sha256 is the real digest of the staged wasm — computed by
    // the script, never copied from the manifest.
    assert_eq!(hello.wasm_sha256, sha256_hex(b"fake wasm bytes for hello"));
    assert_eq!(bare.wasm_sha256, sha256_hex(b"bare wasm bytes"));

    // The publisher sidecar is carried verbatim into `sig`; an absent
    // sidecar is an unsigned entry (empty string, not a missing field).
    assert_eq!(hello.sig, format!("remotease:{}", B64.encode([9u8; 64])));
    assert_eq!(bare.sig, "");

    // Metadata round-trips untouched.
    assert_eq!(hello.version, "1.2.3");
    assert_eq!(bare.version, "0.1.0-rc.1+build.5");
    assert_eq!(hello.publisher, "remotease");
    assert_eq!(hello.abi, 1);
    assert_eq!(hello.required_caps, vec!["ssh.exec".to_string()]);
    assert_eq!(bare.required_caps, Vec::<String>::new());
    assert_eq!(hello.homepage.as_deref(), Some("https://example.com/hello"));
    assert_eq!(bare.homepage, None);
}

#[test]
fn manifest_entry_without_wasm_fails() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("plugins-index.toml"),
        r#"
[[entries]]
id = "ghost"
name = "Ghost"
version = "1.0.0"
publisher = "remotease"
wasm_url = "https://example.com/plugins/ghost-1.0.0.wasm"
abi = 1
description = "No wasm staged"
"#,
    )
    .unwrap();
    let out = run_script(tmp.path());
    assert!(!out.status.success(), "expected failure: {}", stderr(&out));
    assert!(
        !tmp.path().join("plugins-index.json").exists(),
        "no index is emitted on failure"
    );
}

#[test]
fn invalid_entry_field_fails_before_signing() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("bad.wasm"), b"bytes").unwrap();
    fs::write(
        tmp.path().join("plugins-index.toml"),
        r#"
[[entries]]
id = "bad"
name = "Bad"
version = "not-semver"
publisher = "remotease"
wasm_url = "https://example.com/plugins/bad-1.0.0.wasm"
abi = 1
description = "Garbage version"
"#,
    )
    .unwrap();
    let out = run_script(tmp.path());
    assert!(
        !out.status.success(),
        "a signed-but-invalid index must be impossible to emit: {}",
        stderr(&out)
    );
}

#[test]
fn index_toml_manifest_resolves_by_default() {
    // The official release catalog keeps its manifest at
    // `catalog/index.toml` (not `plugins-index.toml`) and stamps it with
    // a top-level `schema_version` marker that `verify-tag.sh` compares
    // against the workspace ABI. The script must resolve that filename
    // on its own and leave `schema_version` out of the signed payload —
    // `verify_index` re-canonicalizes, so an unexpected field would
    // break verification.
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("hello.wasm"), b"hello wasm bytes").unwrap();
    fs::write(
        tmp.path().join("index.toml"),
        r#"
schema_version = 1

[[entries]]
id = "hello"
name = "Hello"
version = "1.0.0"
publisher = "remotease"
wasm_url = "https://example.com/plugins/hello-1.0.0.wasm"
abi = 1
description = "Official-catalog layout"
"#,
    )
    .unwrap();
    let out = run_script(tmp.path());
    assert!(
        out.status.success(),
        "catalog/index.toml must resolve without --manifest: {}",
        stderr(&out)
    );
    let emitted = fs::read(tmp.path().join("plugins-index.json")).unwrap();
    let index = verify_index(&emitted, &fixture_key().verifying_key())
        .expect("index.toml output must still verify");
    assert_eq!(index.entries.len(), 1);
    assert_eq!(index.entries[0].id, "hello");
}

#[test]
fn sig_sidecar_publisher_mismatch_fails() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("hello.wasm"), b"bytes").unwrap();
    // The manifest credits `remotease` but the sidecar was signed as
    // `mallory` — shipping it would list a publisher the signature
    // does not attest.
    fs::write(
        tmp.path().join("hello.wasm.sig"),
        format!("mallory:{}\n", B64.encode([9u8; 64])),
    )
    .unwrap();
    fs::write(
        tmp.path().join("plugins-index.toml"),
        r#"
[[entries]]
id = "hello"
name = "Hello"
version = "1.0.0"
publisher = "remotease"
wasm_url = "https://example.com/plugins/hello-1.0.0.wasm"
abi = 1
description = "Mismatched sig"
"#,
    )
    .unwrap();
    let out = run_script(tmp.path());
    assert!(!out.status.success(), "{}", stderr(&out));
}

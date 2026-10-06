//! `scripts/verify-tag.sh` catalog gate — when `catalog/index.toml` is
//! staged for a release, the tag check must also refuse a catalog whose
//! entries are not semver or whose `schema_version` diverges from the
//! workspace's supported plugin ABI
//! (`remotease_plugin_abi::ABI_VERSION`). A release with no catalog
//! inputs must skip the gate cleanly.
//!
//! The script derives the repo root from its own path, so each test
//! copies it into a scratch fixture root (`scripts/` + `Cargo.toml` +
//! `CHANGELOG.md` + the plugin-abi `lib.rs`) and runs it there — the
//! real repo is never touched.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/verify-tag.sh")
        .canonicalize()
        .expect("scripts/verify-tag.sh must exist")
}

/// A minimal repo root good enough for verify-tag.sh: the workspace
/// version the tag is checked against, a matching CHANGELOG section,
/// and the ABI constant the catalog gate compares `schema_version` to.
fn write_fixture_root(root: &Path) {
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::copy(script(), root.join("scripts/verify-tag.sh")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace.package]\nversion = \"1.2.3\"\n",
    )
    .unwrap();
    fs::write(
        root.join("CHANGELOG.md"),
        "# Changelog\n\n## [1.2.3] - 2026-10-06\n\n- fixture\n",
    )
    .unwrap();
    let abi_dir = root.join("crates/remotease-plugin-abi/src");
    fs::create_dir_all(&abi_dir).unwrap();
    fs::write(abi_dir.join("lib.rs"), "pub const ABI_VERSION: u32 = 1;\n").unwrap();
}

fn write_catalog(root: &Path, index_toml: &str) {
    let dir = root.join("catalog");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("index.toml"), index_toml).unwrap();
}

fn run_gate(root: &Path) -> Output {
    Command::new("bash")
        .arg(root.join("scripts/verify-tag.sh"))
        .arg("v1.2.3")
        .output()
        .expect("failed to spawn verify-tag.sh")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

const GOOD_CATALOG: &str = r#"
schema_version = 1

[[entries]]
id = "hello"
name = "Hello"
version = "1.2.3"
publisher = "remotease"
wasm_url = "https://example.com/plugins/hello-1.2.3.wasm"
abi = 1
required_caps = ["ssh.exec"]
description = "Says hello"

[[entries]]
id = "bare"
name = "Bare"
version = "0.1.0-rc.1+build.5"
publisher = "someone-else"
wasm_url = "https://example.com/plugins/bare-0.1.0.wasm"
abi = 1
description = "Ships unsigned"
"#;

#[test]
fn tag_gate_passes_with_no_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture_root(tmp.path());
    let out = run_gate(tmp.path());
    assert!(
        out.status.success(),
        "a release without catalog inputs must skip cleanly: {}",
        stderr(&out)
    );
}

#[test]
fn tag_gate_passes_with_valid_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture_root(tmp.path());
    write_catalog(tmp.path(), GOOD_CATALOG);
    let out = run_gate(tmp.path());
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn non_semver_entry_version_fails() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture_root(tmp.path());
    write_catalog(
        tmp.path(),
        &GOOD_CATALOG
            .replace("1.2.3", "not-semver")
            .replace("hello-1.2.3.wasm", "hello-not-semver.wasm"),
    );
    let out = run_gate(tmp.path());
    assert!(
        !out.status.success(),
        "a non-semver catalog entry must fail the tag gate"
    );
    assert!(
        stderr(&out).contains("semver"),
        "stderr should name the problem: {}",
        stderr(&out)
    );
}

#[test]
fn catalog_schema_version_mismatch_fails() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture_root(tmp.path());
    // ABI_VERSION in the fixture lib.rs is 1 — a catalog generated for a
    // different index schema must not ship under this workspace.
    write_catalog(
        tmp.path(),
        &GOOD_CATALOG.replace("schema_version = 1", "schema_version = 99"),
    );
    let out = run_gate(tmp.path());
    assert!(
        !out.status.success(),
        "schema_version != ABI_VERSION must fail the tag gate"
    );
    assert!(
        stderr(&out).contains("schema_version"),
        "stderr should name the problem: {}",
        stderr(&out)
    );
}

#[test]
fn catalog_missing_schema_version_fails() {
    let tmp = tempfile::tempdir().unwrap();
    write_fixture_root(tmp.path());
    write_catalog(
        tmp.path(),
        &GOOD_CATALOG.replace("schema_version = 1\n", ""),
    );
    let out = run_gate(tmp.path());
    assert!(
        !out.status.success(),
        "an unstamped catalog must fail the tag gate"
    );
}

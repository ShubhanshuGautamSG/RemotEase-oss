//! Hostile or broken modules at load and invoke time. None needs the
//! wasm32-wasip1 fixture: each module is a few lines of WAT. Whatever the
//! module does, the result is an error value, never a hang or a panic, and
//! the host keeps accepting well-formed plugins afterwards.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use remotease_plugin_abi::HostCallRequest;
use remotease_plugins::{GuestCtx, GuestServices, PluginError, PluginHost};
use remotease_registry::CapabilityError;
use serde_json::{Value, json};

fn write_wasm(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut f = tempfile::Builder::new().suffix(".wasm").tempfile().unwrap();
    f.write_all(bytes).unwrap();
    f
}

fn module(wat: &str) -> tempfile::NamedTempFile {
    write_wasm(&wat::parse_str(wat).unwrap())
}

/// A module whose `remotease_manifest` returns `json` from a data segment.
/// `extra` is spliced in for extra items such as a start function; the
/// invoke export returns `invoke_result`.
fn plugin(json: &str, extra: &str, invoke_result: i64) -> tempfile::NamedTempFile {
    let escaped = json.replace('\\', "\\\\").replace('"', "\\\"");
    let packed = (1024_i64 << 32) | json.len() as i64;
    module(&format!(
        r#"(module
          (memory (export "memory") 2)
          (data (i32.const 1024) "{escaped}")
          {extra}
          (func (export "remotease_manifest") (result i64) (i64.const {packed}))
          (func (export "remotease_alloc") (param i32) (result i32) (i32.const 4096))
          (func (export "remotease_dealloc") (param i32 i32))
          (func (export "remotease_invoke") (param i64) (result i64) (i64.const {invoke_result})))"#
    ))
}

fn manifest(id: &str, caps: &[&str]) -> String {
    let decls: Vec<Value> = caps
        .iter()
        .map(|name| {
            json!({
                "name": name,
                "flags": { "destructive": false, "human_only": false, "long_running": false },
                "schema": { "input": {}, "output": {} },
            })
        })
        .collect();
    json!({
        "abi": 1, "id": id, "name": id, "version": "0.0.1",
        "capabilities": decls, "required_caps": [],
    })
    .to_string()
}

struct NoServices;

#[async_trait]
impl GuestServices for NoServices {
    async fn cap_call(&self, _: &str, _: HostCallRequest) -> Result<Value, CapabilityError> {
        Err(CapabilityError::Internal("unused".into()))
    }
    async fn kv_get(&self, _: &str, _: &str) -> Result<Option<Value>, CapabilityError> {
        Ok(None)
    }
    async fn kv_set(&self, _: &str, _: &str, _: Value) -> Result<(), CapabilityError> {
        Ok(())
    }
    async fn kv_delete(&self, _: &str, _: &str) -> Result<(), CapabilityError> {
        Ok(())
    }
    async fn log(&self, _: &str, _: &str) {}
    async fn job_checkpoint(&self, _: &str, _: &str) -> Result<(), CapabilityError> {
        Ok(())
    }
    async fn job_submit(
        &self,
        _: &str,
        _: &str,
        _: Value,
        _: bool,
    ) -> Result<i64, CapabilityError> {
        Ok(0)
    }
}

fn ctx() -> GuestCtx {
    GuestCtx {
        services: Arc::new(NoServices),
        in_job: false,
    }
}

#[tokio::test]
async fn an_empty_file_fails_load() {
    let host = PluginHost::new().unwrap();
    let err = host.load(write_wasm(b"").path()).await.unwrap_err();
    assert!(matches!(err, PluginError::Load(_)), "{err}");
}

#[tokio::test]
async fn a_valid_header_with_a_truncated_body_fails_load() {
    let whole = wat::parse_str(r#"(module (memory (export "memory") 1))"#).unwrap();
    let host = PluginHost::new().unwrap();
    for cut in [4, 8, whole.len() - 1] {
        let err = host
            .load(write_wasm(&whole[..cut]).path())
            .await
            .unwrap_err();
        assert!(matches!(err, PluginError::Load(_)), "cut at {cut}: {err}");
    }
}

#[tokio::test]
async fn a_start_function_that_spins_forever_is_stopped_by_fuel() {
    // Runs during instantiation, before any export is called.
    let file = plugin(
        &manifest("spinner", &["spin.run"]),
        "(func $spin (loop (br 0))) (start $spin)",
        0,
    );
    let host = PluginHost::new().unwrap();
    let err = tokio::time::timeout(Duration::from_secs(60), host.load(file.path()))
        .await
        .expect("load must not hang")
        .unwrap_err();
    assert!(matches!(err, PluginError::Load(_)), "{err}");
}

#[tokio::test]
async fn a_manifest_that_is_not_json_is_a_manifest_error() {
    let host = PluginHost::new().unwrap();
    let err = host
        .load(plugin("this is not json", "", 0).path())
        .await
        .unwrap_err();
    assert!(matches!(err, PluginError::Manifest(_)), "{err}");
}

#[tokio::test]
async fn duplicate_capability_names_in_one_manifest_are_rejected() {
    let host = PluginHost::new().unwrap();
    let file = plugin(&manifest("dup", &["dup.run", "dup.run"]), "", 0);
    let err = host.load(file.path()).await.unwrap_err();
    assert!(matches!(err, PluginError::Manifest(_)), "{err}");
}

#[tokio::test]
async fn an_invoke_reply_pointing_outside_memory_is_an_error_not_a_panic() {
    let host = PluginHost::new().unwrap();
    // Reply pointer 0xFFFF_0000, length 0xFFFF: far past the 2-page memory.
    let reply = (0xFFFF_0000_i64 << 32) | 0xFFFF;
    let file = plugin(&manifest("oob", &["oob.run"]), "", reply);
    host.load(file.path()).await.unwrap();
    let err = host
        .invoke("oob", "oob.run", json!({}), ctx())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "internal", "{err}");
}

#[tokio::test]
async fn an_invoke_reply_that_is_not_json_is_an_error() {
    let host = PluginHost::new().unwrap();
    // Reply points at the manifest bytes in memory: readable but not a reply.
    let reply = (1024_i64 << 32) | 5;
    let file = plugin(&manifest("junk", &["junk.run"]), "", reply);
    host.load(file.path()).await.unwrap();
    let err = host
        .invoke("junk", "junk.run", json!({}), ctx())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "internal", "{err}");
}

#[tokio::test]
async fn bad_modules_never_poison_the_host_for_good_ones() {
    let host = PluginHost::new().unwrap();
    for bad in [
        write_wasm(b""),
        write_wasm(b"nope"),
        plugin("{", "", 0),
        plugin(&manifest("d", &["d.x", "d.x"]), "", 0),
    ] {
        assert!(host.load(bad.path()).await.is_err());
    }
    let good = plugin(&manifest("good", &["good.run"]), "", 0);
    let handle = host
        .load(good.path())
        .await
        .expect("good plugin still loads");
    assert_eq!(handle.id, "good");
    // Loading the same plugin twice is refused, and the first stays usable.
    assert!(host.load(good.path()).await.is_err());
}

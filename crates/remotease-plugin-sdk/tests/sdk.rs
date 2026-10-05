//! Native-compilation smoke tests for the guest SDK. `remotease.*` host
//! functions are stubbed off-wasm (`unreachable!`), and the packed
//! `(u32 ptr, u32 len)` buffer convention only fits wasm pointers, so these
//! tests exercise the `remotease_invoke`-equivalent dispatch
//! (`__remotease_invoke_request`) and the manifest document — never the
//! host-call or raw-pointer paths. Task 3's host tests cover those against
//! a real wasm artifact.

use remotease_plugin_sdk::abi::{
    ABI_VERSION, FlagsDecl, HostReply, InvokeRequest, PluginCapabilityDecl, PluginManifest,
    SchemaDecl,
};
use remotease_plugin_sdk::{GuestError, PluginCapability, PluginCtx, plugin_main};
use serde_json::{Value, json};

#[derive(Default)]
struct HelloCap;

impl PluginCapability for HelloCap {
    fn decl() -> PluginCapabilityDecl {
        PluginCapabilityDecl {
            name: "test.hello".to_string(),
            flags: FlagsDecl::default(),
            schema: SchemaDecl {
                input: json!({"type": "object"}),
                output: json!({"type": "object"}),
            },
            gated_steps: None,
        }
    }

    fn call(&self, _ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let name = input["name"].as_str().unwrap_or("?");
        Ok(json!({"greeting": format!("hello {name}")}))
    }
}

#[derive(Default)]
struct PanicCap;

impl PluginCapability for PanicCap {
    fn decl() -> PluginCapabilityDecl {
        PluginCapabilityDecl {
            name: "test.panic".to_string(),
            flags: FlagsDecl::default(),
            schema: SchemaDecl {
                input: json!({}),
                output: json!({}),
            },
            gated_steps: None,
        }
    }

    fn call(&self, _ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        panic!("guest blew up");
    }
}

#[derive(Default)]
struct GateCap;

impl PluginCapability for GateCap {
    fn decl() -> PluginCapabilityDecl {
        PluginCapabilityDecl {
            name: "test.gate".to_string(),
            flags: FlagsDecl {
                destructive: true,
                human_only: false,
                long_running: true,
            },
            schema: SchemaDecl {
                input: json!({}),
                output: json!({}),
            },
            gated_steps: None,
        }
    }

    fn call(&self, ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        ctx.job_checkpoint("gate")?;
        Ok(json!({"done": true}))
    }
}

fn test_manifest() -> PluginManifest {
    PluginManifest {
        abi: ABI_VERSION,
        id: "test-plugin".to_string(),
        name: "Test Plugin".to_string(),
        version: "0.0.0".to_string(),
        capabilities: vec![], // filled from the capability list by plugin_main!
        required_caps: vec![],
    }
}

plugin_main!(test_manifest(), [HelloCap, PanicCap, GateCap]);

/// Run an InvokeRequest through the same dispatch path `remotease_invoke`
/// uses, minus the packed-buffer marshalling (wasm-only).
fn invoke(req: InvokeRequest) -> HostReply {
    __remotease_invoke_request(req)
}

#[test]
fn invoke_dispatches_to_named_capability() {
    let reply = invoke(InvokeRequest {
        capability: "test.hello".to_string(),
        input: json!({"name": "x"}),
        in_job: false,
    });
    assert!(reply.err.is_none(), "unexpected err: {:?}", reply.err);
    assert_eq!(reply.ok, Some(json!({"greeting": "hello x"})));
}

#[test]
fn manifest_reports_capability_decls() {
    let m = __remotease_manifest_document();
    assert_eq!(m.abi, ABI_VERSION);
    assert_eq!(m.id, "test-plugin");
    let names: Vec<&str> = m.capabilities.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["test.hello", "test.panic", "test.gate"]);
    assert!(m.capabilities[2].flags.destructive);
}

#[test]
fn unknown_capability_maps_to_not_found() {
    let reply = invoke(InvokeRequest {
        capability: "test.nope".to_string(),
        input: json!({}),
        in_job: false,
    });
    let err = reply.err.expect("expected error reply");
    assert_eq!(err.code, "not_found");
}

#[test]
fn job_checkpoint_outside_job_is_error() {
    let ctx = PluginCtx::new(false);
    assert!(!ctx.in_job());
    assert!(ctx.job_checkpoint("gate").is_err());

    let reply = invoke(InvokeRequest {
        capability: "test.gate".to_string(),
        input: json!({}),
        in_job: false,
    });
    let err = reply.err.expect("expected error reply");
    assert_eq!(err.code, "internal");
}

#[test]
fn guest_panic_becomes_internal_error_not_trap() {
    let reply = invoke(InvokeRequest {
        capability: "test.panic".to_string(),
        input: json!({}),
        in_job: false,
    });
    let err = reply.err.expect("expected error reply");
    assert_eq!(err.code, "internal");
}

#[test]
fn malformed_invoke_payload_is_invalid_input() {
    let reply =
        remotease_plugin_sdk::export::invoke_bytes(b"not json at all", __remotease_dispatch);
    let err = reply.err.expect("expected error reply");
    assert_eq!(err.code, "invalid_input");
}

#[test]
fn packed_zero_invoke_is_invalid_input_not_ub() {
    // A packed-0 request carries no buffer; the export must treat it as a
    // malformed payload rather than building a null slice. The reply is a
    // leaked packed buffer we cannot read back natively — asserting it is
    // produced at all (nonzero) is what pins the no-crash behavior here.
    assert_ne!(
        remotease_plugin_sdk::export::invoke(0, __remotease_dispatch),
        0
    );
}

#[test]
#[should_panic(expected = "remotease.cap_call is only available inside a wasm guest")]
fn cap_call_panics_via_stub_off_wasm() {
    // Off-wasm the `remotease.*` host fns are `unreachable!` stubs. A ctx
    // call must hit that panic — not crash marshalling a request through a
    // u32-truncated native pointer first.
    let ctx = PluginCtx::new(false);
    let _ = ctx.cap_call("test.hello", json!({}));
}

#[test]
#[should_panic(expected = "remotease.kv_set is only available inside a wasm guest")]
fn kv_set_panics_via_stub_off_wasm() {
    let ctx = PluginCtx::new(false);
    let _ = ctx.kv_set("k", json!({"v": 1}));
}

#[test]
#[should_panic(expected = "remotease.job_submit is only available inside a wasm guest")]
fn job_submit_panics_via_stub_off_wasm() {
    let ctx = PluginCtx::new(true);
    let _ = ctx.job_submit("test.hello", json!({}), false);
}

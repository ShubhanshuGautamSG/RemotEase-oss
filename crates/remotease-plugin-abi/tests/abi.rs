use remotease_plugin_abi::{
    EXPORT_ALLOC, EXPORT_DEALLOC, EXPORT_INVOKE, EXPORT_MANIFEST, FlagsDecl, IMPORT_MODULE,
    InvokeRequest, KvGetReply, PluginCapabilityDecl, PluginManifest, SchemaDecl, pack, unpack,
};
use serde_json::{Value, json};

fn manifest() -> PluginManifest {
    PluginManifest {
        abi: remotease_plugin_abi::ABI_VERSION,
        id: "hello".to_string(),
        name: "Hello".to_string(),
        version: "0.1.0".to_string(),
        capabilities: vec![PluginCapabilityDecl {
            name: "hello.greet".to_string(),
            flags: FlagsDecl {
                destructive: false,
                human_only: false,
                long_running: false,
            },
            schema: SchemaDecl {
                input: json!({"type": "object"}),
                output: json!({"type": "object"}),
            },
            gated_steps: None,
        }],
        required_caps: vec!["ssh.exec".to_string()],
    }
}

#[test]
fn manifest_round_trips() {
    let m = manifest();
    let v: Value = serde_json::to_value(&m).unwrap();
    let back: PluginManifest = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(serde_json::to_value(&back).unwrap(), v);

    for (ptr, len) in [(0u32, 0u32), (u32::MAX, u32::MAX), (7, 1 << 20)] {
        assert_eq!(unpack(pack(ptr, len)), (ptr, len));
    }
}

#[test]
fn invoke_request_shape_is_stable() {
    let req = InvokeRequest {
        capability: "hello.greet".to_string(),
        input: json!({"name": "x"}),
        in_job: true,
    };
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(
        v,
        json!({"capability": "hello.greet", "input": {"name": "x"}, "in_job": true})
    );
}

#[test]
fn kv_get_reply_distinguishes_stored_null_from_absent() {
    // A stored JSON `null` and an absent key must not collapse to the same
    // wire shape — `found` carries the distinction `Option<Value>` cannot.
    let stored_null: KvGetReply =
        serde_json::from_value(json!({"found": true, "value": null})).unwrap();
    assert!(stored_null.found);
    assert_eq!(stored_null.value, Value::Null);

    let absent: KvGetReply = serde_json::from_value(json!({"found": false})).unwrap();
    assert!(!absent.found);
    assert_eq!(absent.value, Value::Null);
}

#[test]
fn export_and_import_names_are_stable() {
    assert_eq!(EXPORT_MANIFEST, "remotease_manifest");
    assert_eq!(EXPORT_INVOKE, "remotease_invoke");
    assert_eq!(EXPORT_ALLOC, "remotease_alloc");
    assert_eq!(EXPORT_DEALLOC, "remotease_dealloc");
    assert_eq!(IMPORT_MODULE, "remotease");
}

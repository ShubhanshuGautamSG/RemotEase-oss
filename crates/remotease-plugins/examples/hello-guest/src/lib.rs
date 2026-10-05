//! Fixture plugin for `remotease-plugins` host tests.
//!
//! Capabilities:
//! - `hello.greet` — the golden path: JSON in, JSON out.
//! - `test.panic` — panics in `call`; the SDK must map it to an `internal`
//!   `HostReply` instead of trapping across the boundary.
//! - `test.spin` — `loop {}`; burns fuel until the host cap stops it.
//! - `test.host_fns` — exercises the `remotease.*` imports end to end
//!   (cap_call, kv set/get, log) against whatever `GuestServices` the host
//!   plugged in.
//! - `test.checkpoint` — calls `job_checkpoint("gate")`; succeeds only when
//!   the invoke runs inside a job.
//! - `test.slow` — `long_running` + `destructive` with `gated_steps:
//!   ["gate"]`: logs, checkpoints at `gate`, logs again. The durable-jobs
//!   fixture.
//! - `test.submit` — calls `job_submit("test.slow", input, true)` and
//!   returns the new job id.
//! - `test.fs_read` — attempts `std::fs` on a host path; the sandbox must
//!   deny it. Returns the leaked contents on success so a broken sandbox
//!   fails loudly.
//! - `test.net_connect` — attempts a TCP connect; networking is denied the
//!   same way.
//! - `test.alloc_1g` — requests a 1 GiB allocation; the 256 MiB memory cap
//!   must deny the growth.
//! - `test.big_log` — sends an 8 KiB line to `log`; the host truncates it.
//! - `test.undeclared_call` — `cap_call`s a capability the manifest never
//!   declared in `required_caps`.

use remotease_plugin_sdk::abi::{FlagsDecl, PluginCapabilityDecl, PluginManifest, SchemaDecl};
use remotease_plugin_sdk::{GuestError, PluginCapability, PluginCtx, plugin_main};
use serde_json::{Value, json};

fn decl(name: &str) -> PluginCapabilityDecl {
    PluginCapabilityDecl {
        name: name.to_string(),
        flags: FlagsDecl::default(),
        schema: SchemaDecl {
            input: json!({"type": "object"}),
            output: json!({"type": "object"}),
        },
        gated_steps: None,
    }
}

#[derive(Default)]
struct Greet;

impl PluginCapability for Greet {
    fn decl() -> PluginCapabilityDecl {
        decl("hello.greet")
    }

    fn call(&self, _ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .ok_or(GuestError::InvalidInput)?;
        Ok(json!({ "greeting": format!("hello {name}") }))
    }
}

#[derive(Default)]
struct Panic;

impl PluginCapability for Panic {
    fn decl() -> PluginCapabilityDecl {
        decl("test.panic")
    }

    fn call(&self, _ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        panic!("guest boom");
    }
}

#[derive(Default)]
struct Spin;

impl PluginCapability for Spin {
    fn decl() -> PluginCapabilityDecl {
        decl("test.spin")
    }

    fn call(&self, _ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        loop {}
    }
}

#[derive(Default)]
struct HostFns;

impl PluginCapability for HostFns {
    fn decl() -> PluginCapabilityDecl {
        decl("test.host_fns")
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let echoed = ctx.cap_call("platform.echo", json!({ "n": 1 }))?;
        ctx.kv_set("k", json!({ "stored": input }))?;
        let got = ctx.kv_get("k")?;
        ctx.log("hello from guest");
        Ok(json!({ "echoed": echoed, "kv": got }))
    }
}

#[derive(Default)]
struct Checkpoint;

impl PluginCapability for Checkpoint {
    fn decl() -> PluginCapabilityDecl {
        decl("test.checkpoint")
    }

    fn call(&self, ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        ctx.job_checkpoint("gate")?;
        Ok(json!({ "ok": true }))
    }
}

/// A durable-job capability: `destructive` + `long_running`, with `gate`
/// declared as its approval-gated step. Logs before and after the
/// checkpoint so the job log shows the approval resume point.
#[derive(Default)]
struct Slow;

impl PluginCapability for Slow {
    fn decl() -> PluginCapabilityDecl {
        PluginCapabilityDecl {
            name: "test.slow".to_string(),
            flags: FlagsDecl {
                destructive: true,
                human_only: false,
                long_running: true,
            },
            schema: SchemaDecl {
                input: json!({"type": "object"}),
                output: json!({"type": "object"}),
            },
            gated_steps: Some(vec!["gate".to_string()]),
        }
    }

    fn call(&self, ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        ctx.log("slow:before gate");
        ctx.job_checkpoint("gate")?;
        ctx.log("slow:after gate");
        Ok(json!({ "slow": true }))
    }
}

/// Submits `test.slow` as an approval-gated durable job and returns the id.
#[derive(Default)]
struct Submit;

impl PluginCapability for Submit {
    fn decl() -> PluginCapabilityDecl {
        decl("test.submit")
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let job_id = ctx.job_submit("test.slow", input, true)?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// Sandbox probe: reads a host path. Any success leaks the contents so the
/// test catches it; the expected path is an error from the no-preopens WASI
/// view.
#[derive(Default)]
struct FsRead;

impl PluginCapability for FsRead {
    fn decl() -> PluginCapabilityDecl {
        decl("test.fs_read")
    }

    fn call(&self, _ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        match std::fs::read_to_string("/etc/passwd") {
            Ok(contents) => Ok(json!({ "leaked": contents })),
            Err(e) => Err(GuestError::Internal(format!("host fs unreachable: {e}"))),
        }
    }
}

/// Sandbox probe: opens a TCP connection. Same contract as `FsRead`.
#[derive(Default)]
struct NetConnect;

impl PluginCapability for NetConnect {
    fn decl() -> PluginCapabilityDecl {
        decl("test.net_connect")
    }

    fn call(&self, _ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        match std::net::TcpStream::connect("127.0.0.1:1") {
            Ok(_) => Ok(json!({ "leaked": "connected" })),
            Err(e) => Err(GuestError::Internal(format!("network unreachable: {e}"))),
        }
    }
}

/// Sandbox probe: reserves a 1 GiB vector — far over the host's per-invoke
/// memory cap. `try_reserve` turns the denied `memory.grow` into a guest
/// error instead of an abort.
#[derive(Default)]
struct BigAlloc;

impl PluginCapability for BigAlloc {
    fn decl() -> PluginCapabilityDecl {
        decl("test.alloc_1g")
    }

    fn call(&self, _ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        let mut v: Vec<u8> = Vec::new();
        match v.try_reserve_exact(1 << 30) {
            Ok(()) => Ok(json!({ "leaked": v.capacity() })),
            Err(e) => Err(GuestError::Internal(format!("big alloc denied: {e}"))),
        }
    }
}

/// Sends an 8 KiB line to `log`; the host clamps log input at 4 KiB.
#[derive(Default)]
struct BigLog;

impl PluginCapability for BigLog {
    fn decl() -> PluginCapabilityDecl {
        decl("test.big_log")
    }

    fn call(&self, ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        ctx.log(&"x".repeat(8192));
        Ok(json!({ "ok": true }))
    }
}

/// Calls a capability the manifest did not declare in `required_caps`
/// (`platform.echo` is the only declaration); the host must deny it.
#[derive(Default)]
struct UndeclaredCall;

impl PluginCapability for UndeclaredCall {
    fn decl() -> PluginCapabilityDecl {
        decl("test.undeclared_call")
    }

    fn call(&self, ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        ctx.cap_call("platform.whoami", json!({}))?;
        Ok(json!({ "reached": true }))
    }
}

plugin_main!(
    PluginManifest {
        abi: remotease_plugin_sdk::abi::ABI_VERSION,
        id: "hello".to_string(),
        name: "Hello Guest".to_string(),
        version: "0.1.0".to_string(),
        capabilities: Vec::new(),
        required_caps: vec!["platform.echo".to_string()],
    },
    [
        Greet,
        Panic,
        Spin,
        HostFns,
        Checkpoint,
        Slow,
        Submit,
        FsRead,
        NetConnect,
        BigAlloc,
        BigLog,
        UndeclaredCall
    ]
);

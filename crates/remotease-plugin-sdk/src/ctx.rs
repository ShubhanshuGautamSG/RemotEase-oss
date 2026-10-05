//! [`PluginCtx`] — the guest's only door to the platform. Every method
//! marshals a request struct through `pack`/`unpack` buffers to a
//! `remotease.*` host function and decodes the `HostReply`.

use remotease_plugin_abi::{
    HostCallRequest, HostReply, JobCheckpointRequest, JobSubmitRequest, KvDeleteRequest,
    KvGetReply, KvGetRequest, KvSetRequest, LogRequest,
};
use serde::Serialize;
use serde_json::Value;

use crate::GuestError;

/// `remotease.*` host functions on wasm — the only outward door a plugin
/// has (no filesystem, no network, no ambient authority).
#[cfg(target_arch = "wasm32")]
mod host {
    #[link(wasm_import_module = "remotease")]
    unsafe extern "C" {
        pub fn cap_call(packed: u64) -> u64;
        pub fn kv_get(packed: u64) -> u64;
        pub fn kv_set(packed: u64) -> u64;
        pub fn kv_delete(packed: u64) -> u64;
        pub fn log(packed: u64) -> u64;
        pub fn job_checkpoint(packed: u64) -> u64;
        pub fn job_submit(packed: u64) -> u64;
    }
}

/// Native stubs so the crate compiles and unit-tests off-wasm. Calling one
/// is a bug — tests exercise manifest/dispatch only.
#[cfg(not(target_arch = "wasm32"))]
mod host {
    macro_rules! stub {
        ($($name:ident),* $(,)?) => {
            $(
                pub unsafe extern "C" fn $name(_packed: u64) -> u64 {
                    unreachable!(concat!(
                        "remotease.",
                        stringify!($name),
                        " is only available inside a wasm guest"
                    ))
                }
            )*
        };
    }

    stub!(
        cap_call,
        kv_get,
        kv_set,
        kv_delete,
        log,
        job_checkpoint,
        job_submit
    );
}

/// Per-invocation context handed to [`crate::PluginCapability::call`].
#[derive(Debug, Clone, Copy)]
pub struct PluginCtx {
    in_job: bool,
}

impl PluginCtx {
    /// Built by the `remotease_invoke` boundary from `InvokeRequest.in_job`;
    /// public so guest code and tests can reason about it.
    pub fn new(in_job: bool) -> Self {
        PluginCtx { in_job }
    }

    /// Whether this invocation runs inside a durable job (gates
    /// [`Self::job_checkpoint`]).
    pub fn in_job(&self) -> bool {
        self.in_job
    }

    /// Invoke another capability through the host registry. The host checks
    /// the target against this plugin's `required_caps` and runs it under
    /// the *caller's* actor — a plugin is never an actor itself.
    pub fn cap_call(&self, cap: &str, input: Value) -> Result<Value, GuestError> {
        call(
            host::cap_call,
            "cap_call",
            &HostCallRequest {
                capability: cap.to_string(),
                input,
            },
        )
    }

    /// Read a key from this plugin's own kv namespace. The reply's `found`
    /// flag keeps a stored JSON `null` (`Some(Value::Null)`) distinct from
    /// an absent key (`None`).
    pub fn kv_get(&self, key: &str) -> Result<Option<Value>, GuestError> {
        let value = call(
            host::kv_get,
            "kv_get",
            &KvGetRequest {
                key: key.to_string(),
            },
        )?;
        let reply: KvGetReply = serde_json::from_value(value)
            .map_err(|e| GuestError::Internal(format!("bad kv_get reply: {e}")))?;
        Ok(reply.found.then_some(reply.value))
    }

    /// Write a key in this plugin's own kv namespace.
    pub fn kv_set(&self, key: &str, value: Value) -> Result<(), GuestError> {
        call(
            host::kv_set,
            "kv_set",
            &KvSetRequest {
                key: key.to_string(),
                value,
            },
        )?;
        Ok(())
    }

    /// Delete a key from this plugin's own kv namespace.
    pub fn kv_delete(&self, key: &str) -> Result<(), GuestError> {
        call(
            host::kv_delete,
            "kv_delete",
            &KvDeleteRequest {
                key: key.to_string(),
            },
        )?;
        Ok(())
    }

    /// Emit a log line. Routed to tracing host-side (and to the job log
    /// when this invocation runs inside a job). Logging never fails the
    /// capability, so reply errors are dropped.
    pub fn log(&self, line: &str) {
        let _ = call(
            host::log,
            "log",
            &LogRequest {
                line: line.to_string(),
            },
        );
    }

    /// Pause at a named approval/checkpoint step inside a durable job.
    /// Errors when this invocation is not running inside a job — the check
    /// happens guest-side so the failure is deterministic even before the
    /// host sees the call.
    pub fn job_checkpoint(&self, step: &str) -> Result<(), GuestError> {
        if !self.in_job {
            return Err(GuestError::Internal("not in a job".to_string()));
        }
        call(
            host::job_checkpoint,
            "job_checkpoint",
            &JobCheckpointRequest {
                step: step.to_string(),
            },
        )?;
        Ok(())
    }

    /// Submit a capability as a durable job; returns the new job id.
    pub fn job_submit(
        &self,
        cap: &str,
        input: Value,
        requires_approval: bool,
    ) -> Result<i64, GuestError> {
        let value = call(
            host::job_submit,
            "job_submit",
            &JobSubmitRequest {
                capability: cap.to_string(),
                input,
                requires_approval,
            },
        )?;
        value
            .as_i64()
            .ok_or_else(|| GuestError::Internal("job_submit reply was not a job id".to_string()))
    }
}

/// Serialize `req`, copy it into a fresh guest buffer, invoke host fn `f`,
/// copy the reply out, and free both buffers.
#[cfg(target_arch = "wasm32")]
fn host_call(
    f: unsafe extern "C" fn(u64) -> u64,
    _name: &'static str,
    req: &impl Serialize,
) -> Result<HostReply, GuestError> {
    use remotease_plugin_abi::{pack, unpack};

    use crate::export;

    let bytes = serde_json::to_vec(req).map_err(|e| GuestError::Internal(e.to_string()))?;
    let request_ptr = export::alloc(bytes.len() as u32);
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), request_ptr as *mut u8, bytes.len()) };

    let packed_reply = unsafe { f(pack(request_ptr, bytes.len() as u32)) };
    unsafe { export::dealloc(request_ptr, bytes.len() as u32) };

    let (reply_ptr, reply_len) = unpack(packed_reply);
    if reply_ptr == 0 {
        // A packed-0 reply names no buffer; a null slice is UB even at
        // len 0, so treat it as a host bug like any malformed reply.
        return Err(GuestError::Internal("null host reply".to_string()));
    }
    let reply_bytes =
        unsafe { core::slice::from_raw_parts(reply_ptr as *const u8, reply_len as usize).to_vec() };
    unsafe { export::dealloc(reply_ptr, reply_len) };

    serde_json::from_slice(&reply_bytes)
        .map_err(|e| GuestError::Internal(format!("bad host reply: {e}")))
}

/// Off-wasm twin of [`host_call`]. The packed (u32 ptr, u32 len)
/// convention cannot hold a native 64-bit pointer, so marshalling would
/// write through a truncated address — and the `host` stubs are
/// `extern "C"`, where a panic aborts instead of unwinding. Panic here
/// with the stub's message before any buffer is touched.
#[cfg(not(target_arch = "wasm32"))]
fn host_call(
    _f: unsafe extern "C" fn(u64) -> u64,
    name: &'static str,
    _req: &impl Serialize,
) -> Result<HostReply, GuestError> {
    unreachable!("remotease.{name} is only available inside a wasm guest")
}

/// [`host_call`] plus `HostReply` decoding: `ok` wins on success, `err`
/// maps back to [`GuestError`]. A reply with neither set is a host bug.
fn call(
    f: unsafe extern "C" fn(u64) -> u64,
    name: &'static str,
    req: &impl Serialize,
) -> Result<Value, GuestError> {
    let reply = host_call(f, name, req)?;
    match (reply.ok, reply.err) {
        (Some(value), None) => Ok(value),
        (_, Some(err)) => Err(GuestError::from_host_error(err)),
        (None, None) => Err(GuestError::Internal("empty host reply".to_string())),
    }
}

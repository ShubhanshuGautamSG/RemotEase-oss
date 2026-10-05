//! Bodies behind the four ABI exports plus the [`plugin_main!`] macro that
//! emits them. Everything here is panic-safe: a guest panic surfaces as a
//! `HostReply` `internal` error, never a trap across the boundary.

use remotease_plugin_abi::{HostError, HostReply, InvokeRequest, PluginManifest, pack, unpack};
use serde_json::Value;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::{GuestError, PluginCtx};

/// Allocate `len` bytes of guest memory for the host to write into.
/// The allocation is a `Vec::with_capacity(len)` leak — capacity equals
/// length exactly so [`dealloc`] can reconstruct it.
pub fn alloc(len: u32) -> u32 {
    let mut buf = Vec::<u8>::with_capacity(len as usize);
    let ptr = buf.as_mut_ptr();
    core::mem::forget(buf);
    ptr as u32
}

/// Free a buffer previously produced by [`alloc`] or [`leak_bytes`].
///
/// # Safety
/// `ptr`/`len` must name a live buffer created by this crate's allocator
/// with exact capacity `len`; each buffer may be freed only once.
pub unsafe fn dealloc(ptr: u32, len: u32) {
    if ptr != 0 {
        drop(unsafe { Vec::from_raw_parts(ptr as *mut u8, len as usize, len as usize) });
    }
}

/// Leak `bytes` into guest memory as an exact-size boxed slice and return
/// the packed `(ptr, len)` the boundary passes to the caller.
fn leak_bytes(bytes: Vec<u8>) -> u64 {
    let boxed: Box<[u8]> = bytes.into_boxed_slice();
    let len = boxed.len() as u32;
    let ptr = Box::into_raw(boxed) as *mut u8;
    pack(ptr as u32, len)
}

/// `remotease_manifest` body: serialize the manifest and return it packed.
/// Serialization failure is impossible for this shape; a `0` reply lets the
/// host report a clean load error instead of reading garbage.
pub fn manifest_packed(manifest: &PluginManifest) -> u64 {
    match serde_json::to_vec(manifest) {
        Ok(bytes) => leak_bytes(bytes),
        Err(_) => 0,
    }
}

/// Capability routing, shared by the packed export (wasm) and native
/// tests.
pub type DispatchFn = fn(&str, &PluginCtx, Value) -> Result<Value, GuestError>;

/// `remotease_invoke` body: read the [`InvokeRequest`] the host wrote into
/// guest memory, run the request, and return a packed [`HostReply`]. Only
/// meaningful on wasm — the packed `(u32 ptr, u32 len)` convention cannot
/// hold native 64-bit pointers, which is why the Value-level
/// [`invoke_request`]/[`invoke_bytes`] helpers exist for native tests.
pub fn invoke(packed: u64, dispatch: DispatchFn) -> u64 {
    let (ptr, len) = unpack(packed);
    // A packed-0 request names no buffer; a null slice is UB even at len 0,
    // so read it as empty — the parse below reports `invalid_input`.
    let request = if ptr == 0 {
        Vec::new()
    } else {
        unsafe { core::slice::from_raw_parts(ptr as *const u8, len as usize).to_vec() }
    };
    unsafe { dealloc(ptr, len) };

    let reply = invoke_bytes(&request, dispatch);
    let bytes = serde_json::to_vec(&reply).unwrap_or_default();
    leak_bytes(bytes)
}

/// Parse an [`InvokeRequest`] from bytes and run it. Malformed payloads are
/// `invalid_input`, never a panic.
pub fn invoke_bytes(request: &[u8], dispatch: DispatchFn) -> HostReply {
    match serde_json::from_slice::<InvokeRequest>(request) {
        Ok(req) => invoke_request(req, dispatch),
        Err(e) => HostReply {
            ok: None,
            err: Some(HostError {
                code: "invalid_input".to_string(),
                message: format!("bad invoke request: {e}"),
            }),
        },
    }
}

/// The Value-level heart of `remotease_invoke`: build the [`PluginCtx`],
/// dispatch, map the result to a [`HostReply`]. Any panic in guest code is
/// caught and mapped to `internal` rather than trapping across the ABI.
pub fn invoke_request(req: InvokeRequest, dispatch: DispatchFn) -> HostReply {
    catch_unwind(AssertUnwindSafe(|| {
        let ctx = PluginCtx::new(req.in_job);
        match dispatch(&req.capability, &ctx, req.input) {
            Ok(value) => HostReply {
                ok: Some(value),
                err: None,
            },
            Err(e) => HostReply {
                ok: None,
                err: Some(e.to_host_error()),
            },
        }
    }))
    .unwrap_or_else(|_| HostReply {
        ok: None,
        err: Some(HostError {
            code: "internal".to_string(),
            message: "guest panicked".to_string(),
        }),
    })
}

/// Emit the full plugin entry surface: the four `remotease_*` exports, the
/// `remotease.*` host-function declarations, and the capability dispatch
/// table.
///
/// Usage (once per plugin crate, at crate root):
///
/// ```ignore
/// plugin_main!(manifest(), [HelloCap, HardenCap]);
/// ```
///
/// `$manifest` evaluates to a [`PluginManifest`]; its `capabilities` field
/// is always replaced by the `decl()`s of the listed capabilities so the
/// manifest can never drift from the dispatch table. Each capability type
/// must implement `Default` — `remotease_invoke` constructs one per call.
#[macro_export]
macro_rules! plugin_main {
    ($manifest:expr, [$($cap:ty),* $(,)?]) => {
        /// `remotease.*` host functions — declared here as well as in the
        /// SDK so the plugin crate's import surface is self-describing.
        #[cfg(target_arch = "wasm32")]
        mod __remotease_host {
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

        fn __remotease_dispatch(
            name: &str,
            ctx: &$crate::PluginCtx,
            input: $crate::serde_json::Value,
        ) -> Result<$crate::serde_json::Value, $crate::GuestError> {
            $(
                if name == <$cap as $crate::PluginCapability>::decl().name {
                    return <$cap as ::core::default::Default>::default().call(ctx, input);
                }
            )*
            Err($crate::GuestError::NotFound)
        }

        /// The manifest the `remotease_manifest` export serializes —
        /// Value-level so native tests can read it.
        fn __remotease_manifest_document() -> $crate::abi::PluginManifest {
            let mut manifest: $crate::abi::PluginManifest = $manifest;
            manifest.capabilities =
                vec![$(<$cap as $crate::PluginCapability>::decl()),*];
            manifest
        }

        /// `remotease_invoke` at the request level — the "dispatch
        /// equivalent" native tests exercise (the packed export only works
        /// under wasm).
        fn __remotease_invoke_request(
            req: $crate::abi::InvokeRequest,
        ) -> $crate::abi::HostReply {
            $crate::export::invoke_request(req, __remotease_dispatch)
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn remotease_manifest() -> u64 {
            $crate::export::manifest_packed(&__remotease_manifest_document())
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn remotease_invoke(packed: u64) -> u64 {
            $crate::export::invoke(packed, __remotease_dispatch)
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn remotease_alloc(len: u32) -> u32 {
            $crate::export::alloc(len)
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn remotease_dealloc(ptr: u32, len: u32) {
            unsafe { $crate::export::dealloc(ptr, len) }
        }
    };
}

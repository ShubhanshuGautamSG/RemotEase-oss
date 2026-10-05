//! Guest-side SDK for Remotease plugins (wasm32-wasip1).
//!
//! A plugin implements [`PluginCapability`] for each capability it provides,
//! then invokes [`plugin_main!`] once at crate root to emit the four ABI
//! exports (`remotease_manifest`, `remotease_invoke`, `remotease_alloc`,
//! `remotease_dealloc`), the `remotease.*` host-function declarations, and
//! the name → capability dispatch table.
//!
//! Guest capabilities are synchronous in source: [`PluginCtx::cap_call`]
//! and [`PluginCtx::job_checkpoint`] are plain extern calls from the
//! guest's view. The host binds them as async functions (wasmtime
//! `async_support`), so a checkpoint parked on approval suspends the
//! invocation rather than blocking a host thread.
//!
//! The crate also compiles natively: `remotease.*` host functions are
//! stubbed with `unreachable!` off-wasm so unit tests can exercise manifest
//! and dispatch logic on the host toolchain.

// Allow the emitted macro code to refer to this crate as
// `::remotease_plugin_sdk` even inside the crate itself.
extern crate self as remotease_plugin_sdk;

pub use remotease_plugin_abi as abi;
pub use serde_json;

pub mod ctx;
pub mod export;

pub use ctx::PluginCtx;

use abi::{HostError, PluginCapabilityDecl};
use serde_json::Value;

/// Guest twin of the host's `Capability` trait.
///
/// `decl()` is static metadata consumed both by `remotease_manifest` (it is
/// serialized into the plugin's `PluginManifest`) and by the dispatch table
/// (name → impl routing in `remotease_invoke`). `call` runs synchronously;
/// long-running work is expressed through jobs (`ctx.job_submit` /
/// `ctx.job_checkpoint`), not async.
///
/// Implementors must also implement `Default` — `remotease_invoke`
/// constructs a fresh instance per call.
pub trait PluginCapability {
    fn decl() -> PluginCapabilityDecl;
    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError>;
}

/// Errors a guest capability may return; `code()` mirrors the host's
/// `CapabilityError::code()` so audit/UI see the same strings regardless of
/// which side produced the failure.
#[derive(Debug)]
pub enum GuestError {
    NotFound,
    PermissionDenied,
    InvalidInput,
    Internal(String),
}

impl GuestError {
    /// Stable wire code — same strings as `CapabilityError::code()`.
    pub fn code(&self) -> &'static str {
        match self {
            GuestError::NotFound => "not_found",
            GuestError::PermissionDenied => "permission_denied",
            GuestError::InvalidInput => "invalid_input",
            GuestError::Internal(_) => "internal",
        }
    }

    /// Guest → wire (`HostReply::err`).
    pub(crate) fn to_host_error(&self) -> HostError {
        HostError {
            code: self.code().to_string(),
            message: self.to_string(),
        }
    }

    /// Wire → guest (`remotease.*` host replies). Unknown codes degrade to
    /// `Internal` so the message is never lost.
    pub(crate) fn from_host_error(err: HostError) -> Self {
        match err.code.as_str() {
            "not_found" => GuestError::NotFound,
            "permission_denied" => GuestError::PermissionDenied,
            "invalid_input" => GuestError::InvalidInput,
            _ => GuestError::Internal(err.message),
        }
    }
}

impl std::fmt::Display for GuestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuestError::NotFound => write!(f, "not found"),
            GuestError::PermissionDenied => write!(f, "permission denied"),
            GuestError::InvalidInput => write!(f, "invalid input"),
            GuestError::Internal(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for GuestError {}

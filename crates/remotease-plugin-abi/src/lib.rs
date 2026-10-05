//! Wire contract between the Remotease host and wasm32-wasip1 plugins.
//!
//! A plugin exports `remotease_manifest`, `remotease_invoke`,
//! `remotease_alloc`, and `remotease_dealloc`; the host supplies `remotease.*`
//! imports (`cap_call`, `kv_*`, `job_*`, `log`). Every string/buffer crosses
//! the boundary as a packed `(ptr, len)` pair — see [`pack`]/[`unpack`].
//!
//! This crate is compiled both by the host and by guests targeting
//! `wasm32-wasip1`, so it must not depend on any host-side crate.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// ABI revision. A plugin whose manifest declares any other version is
/// rejected at load.
pub const ABI_VERSION: u32 = 1;

/// Export returning the plugin's [`PluginManifest`] as packed JSON.
pub const EXPORT_MANIFEST: &str = "remotease_manifest";
/// Export invoked for each capability call; takes and returns packed JSON.
pub const EXPORT_INVOKE: &str = "remotease_invoke";
/// Export the host calls to allocate `len` bytes in guest memory.
pub const EXPORT_ALLOC: &str = "remotease_alloc";
/// Export the host calls to free a buffer it allocated via `remotease_alloc`.
pub const EXPORT_DEALLOC: &str = "remotease_dealloc";

/// Module name of the host functions the guest may import (`remotease.*`).
pub const IMPORT_MODULE: &str = "remotease";

/// What a plugin reports about itself via `remotease_manifest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub abi: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    pub capabilities: Vec<PluginCapabilityDecl>,
    /// Capability names the plugin may reach through `cap_call`. A
    /// `cap_call` on anything not listed here is `permission_denied`.
    pub required_caps: Vec<String>,
}

/// One capability a plugin provides — wire-identical to the registry's
/// capability metadata (`name` + `CapabilityFlags` + `CapabilitySchema`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginCapabilityDecl {
    pub name: String,
    pub flags: FlagsDecl,
    pub schema: SchemaDecl,
    /// Steps a `job_checkpoint` gates behind human approval when the
    /// capability runs as a durable job — the guest-side source of
    /// `JobHandler::destructive_steps`. Absent/`null` means no step gates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gated_steps: Option<Vec<String>>,
}

/// Wire twin of `remotease_registry::CapabilityFlags` — same field names so
/// manifests deserialize identically on both sides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct FlagsDecl {
    /// Runs only inside a job with an approval checkpoint.
    pub destructive: bool,
    /// Rejects `Actor::Agent` callers.
    pub human_only: bool,
    /// Expected to run long; callers should treat it as a job.
    pub long_running: bool,
}

/// Wire twin of `remotease_registry::CapabilitySchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaDecl {
    pub input: Value,
    pub output: Value,
}

/// Payload passed into `remotease_invoke`: which capability, its input, and
/// whether the call runs inside a durable job (gating `job_checkpoint`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvokeRequest {
    pub capability: String,
    pub input: Value,
    pub in_job: bool,
}

/// Payload of the `remotease.cap_call` host function — the capability a
/// guest wants invoked on its behalf.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostCallRequest {
    pub capability: String,
    pub input: Value,
}

/// Payload of `remotease.kv_get`. The reply's `ok` is a [`KvGetReply`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvGetRequest {
    pub key: String,
}

/// Reply payload of `remotease.kv_get`, carried in `HostReply::ok`.
/// `found` distinguishes a stored JSON `null` (`found: true, value: null`)
/// from an absent key (`found: false`) — a bare `Option<Value>` reply
/// cannot, since `null` deserializes to `None` either way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvGetReply {
    pub found: bool,
    /// The stored value when `found` is true (may itself be `null`).
    #[serde(default)]
    pub value: Value,
}

/// Payload of `remotease.kv_set`. Values are scoped to the calling plugin's
/// own kv prefix by the host — a plugin cannot name another app's space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvSetRequest {
    pub key: String,
    pub value: Value,
}

/// Payload of `remotease.kv_delete`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KvDeleteRequest {
    pub key: String,
}

/// Payload of `remotease.log`. The host routes lines to tracing (and the
/// job log when the invoke runs inside a job).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogRequest {
    pub line: String,
}

/// Payload of `remotease.job_checkpoint`. Valid only while the invoke runs
/// inside a durable job; otherwise the host replies `internal`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobCheckpointRequest {
    pub step: String,
}

/// Payload of `remotease.job_submit`. The reply's `ok` is the new job id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSubmitRequest {
    pub capability: String,
    pub input: Value,
    pub requires_approval: bool,
}

/// Result shape every `remotease.*` host function returns to the guest:
/// exactly one of `ok`/`err` is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err: Option<HostError>,
}

/// Error half of [`HostReply`]; `code` mirrors `CapabilityError::code()`
/// (`not_found`, `permission_denied`, `invalid_input`, `rate_limited`,
/// `internal`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostError {
    pub code: String,
    pub message: String,
}

/// Pack a guest-memory `(ptr, len)` pair into the single `u64` every host
/// function and export uses for buffer passing.
pub fn pack(ptr: u32, len: u32) -> u64 {
    (u64::from(ptr) << 32) | u64::from(len)
}

/// Inverse of [`pack`].
pub fn unpack(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

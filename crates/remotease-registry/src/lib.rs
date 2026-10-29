//! Capability registry — the single spine every caller (web UI, MCP agent,
//! later Wasm plugins) invokes through.
//!
//! Every [`Registry::invoke`] runs the same pipeline: capability lookup →
//! `human_only`/actor check → JSON-Schema validation of the input → the
//! capability's `call` → exactly one audit row. Audit rows carry the actor,
//! capability name, a SHA-256 hash of the canonical JSON input, and an
//! outcome code — inputs are never stored raw, so secret material cannot
//! leak through the audit table.
//!
//! The registry carries a [`SecretStore`] handle through [`CallCtx`] but
//! does not enable the secrets crate's `resolver` feature: it can never see
//! decrypted material.

mod audit;
mod capability;
mod ratelimit;
mod registry;
mod telemetry;

pub use audit::input_hash;
pub use capability::{
    AGENT_SESSION_HEADER, Actor, CallCtx, Capability, CapabilityError, CapabilityFlags,
    CapabilityMeta, CapabilitySchema, JobHandler, JobMeta, JobRun, JobsHandle, NoopJobs,
    StepStatus,
};
pub use ratelimit::{DEFAULT_BURST, DEFAULT_RATE_PER_SEC, RateLimiter};
pub use registry::Registry;
pub use telemetry::Telemetry;

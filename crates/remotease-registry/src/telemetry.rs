//! The opt-in local telemetry seam. The registry and the job runner emit
//! through this trait; the concrete sink lives in `remotease-core` (it
//! owns the data dir and the `telemetry.enabled` config). Events are kind
//! plus flat fields only. The contract, documented in
//! `docs/telemetry.md`, is capability names and outcome/state codes —
//! never input payloads, secret refs, IPs, hostnames, or actor
//! identities.

use async_trait::async_trait;
use serde_json::Value;

/// A sink for local telemetry events. Attached to the registry and the
/// job runner at boot only when telemetry is enabled; absent means no
/// events and no filesystem artifacts.
#[async_trait]
pub trait Telemetry: Send + Sync {
    /// Record one event. Implementations must be infallible, never
    /// panic, and never block the executor — telemetry may never change
    /// a call's outcome.
    async fn emit(&self, kind: &str, fields: Value);
}

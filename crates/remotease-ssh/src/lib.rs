//! SSH service for the Remotease platform: a per-VPS russh connection pool
//! with host-key pinning and both key and password auth.

pub mod testserver;

mod client;
mod pool;

pub use client::Timeouts;
pub use pool::{ExecOutput, SshError, SshPool};

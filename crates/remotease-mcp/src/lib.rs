//! MCP server — the agent surface of the platform.
//!
//! Every non-`human_only` registry capability is exposed as an MCP tool
//! named exactly `cap.name`. Each `tools/call` invokes the capability as
//! [`remotease_registry::Actor::Agent`], so agent actions carry the same
//! auth, schema validation, and audit guarantees as UI calls.
//!
//! Transport: stdio — spawned agent CLIs (claude/devin/aider) attach
//! directly. The server never resolves secret refs; capability outputs
//! carry opaque `kind:ulid` strings only.

mod client;
mod server;

pub use client::PlatformClient;
pub use server::McpServer;

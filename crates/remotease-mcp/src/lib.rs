//! MCP server — the agent surface of the platform.
//!
//! Every non-`human_only` registry capability is exposed as an MCP tool
//! named exactly `cap.name`. Each `tools/call` invokes the capability as
//! [`remotease_registry::Actor::Agent`], so agent actions carry the same
//! auth, schema validation, and audit guarantees as UI calls.
//!
//! Transports: stdio — spawned local agent CLIs (claude/devin/aider) attach
//! directly — and streamable HTTP behind `/mcp/{token}` for remote agent
//! shells, where a session-scoped token resolves to the shell's agent id.
//! The server never resolves secret refs; capability outputs
//! carry opaque `kind:ulid` strings only.

mod client;
mod http;
mod server;
mod tokens;

pub use client::PlatformClient;
pub use http::{McpHttpService, McpHttpTransport};
pub use server::McpServer;
pub use tokens::McpTokens;

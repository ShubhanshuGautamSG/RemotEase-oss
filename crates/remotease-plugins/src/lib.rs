//! Host-side loader and invoker for `wasm32-wasip1` Remotease plugins.
//!
//! [`PluginHost`] compiles and instantiates plugin modules under wasmtime,
//! marshals requests/replies as JSON over guest linear memory (the
//! `pack`/`unpack` convention from `remotease-plugin-abi`), and binds the
//! `remotease.*` host functions to a [`GuestServices`] implementation —
//! the platform's bridge lands in `services.rs`.
//!
//! Guests are fully sandboxed: fuel-capped, memory-limited, and the only
//! imports beyond a no-filesystem/no-network WASI view are the
//! `remotease.*` host functions.

mod capability;
mod error;
mod guest;
mod host;
mod job;
mod services;

pub use capability::PluginCapability;
pub use error::PluginError;
pub use host::{GuestCtx, GuestServices, PluginHandle, PluginHost};
pub use job::PluginJobHandler;
pub use services::PlatformServices;

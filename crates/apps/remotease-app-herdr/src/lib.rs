//! The `herdr` app: sets up [herdr](https://herdr.dev)'s `herdr-core`
//! (the persistent terminal/agent server and its `hc` CLI) on any
//! inventory box, so multi-agent sessions that survive a closed window
//! come from herdr instead of being built here.
//!
//! This is a **plugin-only** app — there is no in-tree registration.
//! `src/bin/herdr_plugin.rs` builds for `wasm32-wasip1` and talks to the
//! platform exclusively through `cap_call` (`ssh.*`, `inventory.vps.get`),
//! so it also serves as an end-to-end exercise of the plugin
//! architecture. [`core`] holds the pure logic (scripts, probe parsing,
//! validation, schemas), compiled for both the guest and native tests.

pub mod core;

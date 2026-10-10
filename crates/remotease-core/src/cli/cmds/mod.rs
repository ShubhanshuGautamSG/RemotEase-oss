//! Command implementations, one module per surface. Each takes the
//! resolved [`Transport`] (or makes one) and renders through [`Out`].
mod backlog;
mod dev;
mod fleet;
mod hosts;
mod jobs;
mod misc;
mod plugins;
mod providers;
mod secrets;
mod shell;
mod vm;

pub use backlog::backlog;
pub use dev::dev;
pub use fleet::fleet;
pub use hosts::{exec, hosts, ssh};
pub use jobs::jobs;
pub use misc::{cap, config, init, overview, status};
pub use plugins::plugins;
pub use providers::{market, providers};
pub use secrets::secrets;
pub use shell::shell;
pub use vm::vm;

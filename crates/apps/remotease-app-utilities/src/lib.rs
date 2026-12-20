//! The `utilities` app: small native capabilities that don't warrant
//! their own app crate. First tenant is the GitHub Actions
//! self-hosted runner lifecycle (spec milestone — see
//! `docs/superpowers/plans/2026-10-25-vm-onboarding-and-gh-runner-utility.md`):
//!
//! - `util.gh_runner.setup` — install and start a self-hosted GH Actions
//!   runner on a managed box via SSH.
//! - `util.gh_runner.status` — report whether the runner is configured
//!   and running.
//! - `util.gh_runner.remove` — stop the runner and deregister it from
//!   the repo/org.
//! - `util.github.setup` / `util.github.status` / `util.github.logout` — give a box's SSH user
//!   working GitHub access for `git pull` and `git push` (or take it away).
//!
//! Native-only: this app's work is SSH-executing recipes against
//! managed boxes through the registry's own `ssh.exec` primitive —
//! there is no wasm plugin twin and no `AS_PLUGIN` swap.
//!
//! All three runner capabilities are real implementations (Tasks 6–8 replaced
//! the Task 4 stub bodies).

use std::sync::Arc;

pub mod core;
mod gh_runner_remove;
mod gh_runner_setup;
mod gh_runner_status;
pub mod github;
mod github_logout;
mod github_setup;
mod github_status;

pub use gh_runner_remove::RemoveCapability;
pub use gh_runner_setup::SetupCapability;
pub use gh_runner_status::StatusCapability;
pub use github_logout::GithubLogoutCapability;
pub use github_setup::GithubSetupCapability;
pub use github_status::GithubStatusCapability;

use remotease_registry::{Capability, Registry};

/// The app's capabilities as values — `register` installs exactly
/// these.
pub fn capabilities() -> Vec<Arc<dyn Capability>> {
    vec![
        Arc::new(SetupCapability),
        Arc::new(StatusCapability),
        Arc::new(GithubSetupCapability),
        Arc::new(GithubStatusCapability),
        Arc::new(GithubLogoutCapability),
        Arc::new(RemoveCapability),
    ]
}

/// Register every capability this app provides on `registry`.
pub fn register(registry: &Registry) {
    for cap in capabilities() {
        registry.register(cap);
    }
}

pub mod backup;
pub mod config;
pub mod plugins;
pub mod secrets;
pub mod telemetry;

/// Compile-time build identity, stamped by `build.rs` into `REMOTEASE_*`
/// env consts. `remotease version` / `--version` print it and
/// `GET /api/version` serves it — it is not secret.
pub mod build_info {
    /// Workspace package version (`Cargo.toml`).
    pub const VERSION: &str = env!("REMOTEASE_VERSION");
    /// `git rev-parse --short HEAD` at build time, or `"unknown"` when
    /// built outside a checkout.
    pub const GIT_SHA: &str = env!("REMOTEASE_GIT_SHA");
    /// UTC build date, `YYYY-MM-DD`.
    pub const BUILD_DATE: &str = env!("REMOTEASE_BUILD_DATE");
    /// `0.1.0 (abc1234, built 2026-10-05)` — printed after the binary
    /// name by `remotease version` and `remotease --version`.
    pub const LONG: &str = concat!(
        env!("REMOTEASE_VERSION"),
        " (",
        env!("REMOTEASE_GIT_SHA"),
        ", built ",
        env!("REMOTEASE_BUILD_DATE"),
        ")"
    );
}

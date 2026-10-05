/// Errors surfaced while loading a plugin or preparing its invocation.
/// Errors *from* an invoke — guest traps, fuel exhaustion, capability
/// failures — surface as `CapabilityError` instead so callers see the same
/// error shape as native capabilities.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    /// The module could not be compiled, instantiated, or evaluated: bad
    /// bytes, missing exports, a trapped or out-of-bounds
    /// `remotease_manifest`.
    #[error("plugin load failed: {0}")]
    Load(String),
    /// The plugin's manifest declares an ABI version this host does not
    /// speak.
    #[error("plugin ABI version {0} is not supported")]
    BadAbi(u32),
    /// The manifest bytes were not a valid `PluginManifest`.
    #[error("bad plugin manifest: {0}")]
    Manifest(String),
}

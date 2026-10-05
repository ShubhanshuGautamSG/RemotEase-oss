//! Secrets master-key backend selection for boot.
//!
//! `secrets.backend` (`auto` | `keychain` | `file`, default `auto`) picks
//! which [`KeyBackend`]s [`remotease_secrets::master_key`] consults, and
//! in what order. `auto` prefers the OS keychain and falls back to the
//! `secrets.key` file beside the data dir; an explicit `keychain` still
//! reads the file last — a pre-keychain install's `secrets.key` is
//! migrated into the keychain rather than stranded — but errors on a
//! build/platform with no OS keychain at all: an explicit ask is a boot
//! error, not a silent downgrade. Backend identity is all that is ever
//! named — the passphrase itself is never logged.

use anyhow::Result;
use remotease_secrets::{FileBackend, KeyBackend, SecretString, SecretsError};

use crate::config::Config;

/// A [`KeyBackend`] that reads but declines writes — `put` reports
/// unavailable, so `master_key` never stores into it. Used for the file
/// entry under an explicit `secrets.backend = "keychain"`: it exists to
/// read a pre-keychain install's `secrets.key` for migration, but a
/// generated key must not land on disk — keychain-only was the ask.
struct ReadOnlyBackend(Box<dyn KeyBackend>);

impl KeyBackend for ReadOnlyBackend {
    fn get(&self) -> std::result::Result<Option<SecretString>, SecretsError> {
        self.0.get()
    }

    fn put(&self, _key: &SecretString) -> std::result::Result<bool, SecretsError> {
        Ok(false)
    }

    fn name(&self) -> &'static str {
        self.0.name()
    }
}

/// The ordered backend names `backend` resolves to, given whether this
/// build/platform can provide an OS keychain. Pure — callers decide the
/// availability input so tests never touch a real keychain.
pub fn backend_names(backend: Option<&str>, keychain_available: bool) -> Result<Vec<&'static str>> {
    match backend.unwrap_or("auto") {
        "auto" => Ok(if keychain_available {
            vec!["keychain", "file"]
        } else {
            vec!["file"]
        }),
        // The trailing file is the migration read for installs that flip
        // to `keychain` with a pre-existing secrets.key: the file's key is
        // resolved and promoted into the (empty) keychain by `master_key`
        // instead of a fresh key failing the next decrypt.
        "keychain" if keychain_available => Ok(vec!["keychain", "file"]),
        "keychain" => anyhow::bail!(
            "secrets.backend = \"keychain\" but no OS keychain is available \
             on this build/platform — use \"auto\" or \"file\""
        ),
        "file" => Ok(vec!["file"]),
        other => anyhow::bail!(
            "unknown secrets.backend {other:?}: expected \"auto\", \"keychain\", or \"file\""
        ),
    }
}

/// The ordered [`KeyBackend`]s `serve`/`mcp` pass to
/// [`remotease_secrets::master_key`] for `config`'s `secrets.backend`.
/// The file backend path is `{data_dir}/secrets.key` — the same file
/// pre-keychain installs already hold.
pub fn backends_for(config: &Config) -> Result<Vec<Box<dyn KeyBackend>>> {
    backends_with(
        config,
        remotease_secrets::os_keychain().map(|k| Box::new(k) as Box<dyn KeyBackend>),
    )
}

/// [`backends_for`] with the OS keychain supplied by the caller — the
/// seam tests use to inject a fake keychain (or `None`, as a
/// keychain-less host sees it) so no test ever calls into a real OS
/// keychain. Production callers use `backends_for`.
pub fn backends_with(
    config: &Config,
    keychain: Option<Box<dyn KeyBackend>>,
) -> Result<Vec<Box<dyn KeyBackend>>> {
    if keychain.is_none() && matches!(config.secrets_backend.as_deref(), None | Some("auto")) {
        tracing::warn!(
            "no OS keychain available on this build/platform — \
             secrets.backend = \"auto\" falls back to the secrets.key file backend"
        );
    }
    let names = backend_names(config.secrets_backend.as_deref(), keychain.is_some())?;
    let keychain_only = matches!(config.secrets_backend.as_deref(), Some("keychain"));
    let key_path = config.data_dir.join("secrets.key");
    let mut backends: Vec<Box<dyn KeyBackend>> = Vec::with_capacity(names.len());
    let mut keychain = keychain;
    for name in names {
        match name {
            "keychain" => {
                backends.push(keychain.take().expect("keychain name implies availability"))
            }
            "file" => {
                let file: Box<dyn KeyBackend> = Box::new(FileBackend::new(key_path.clone()));
                backends.push(if keychain_only {
                    Box::new(ReadOnlyBackend(file))
                } else {
                    file
                });
            }
            other => unreachable!("backend_names emitted {other}"),
        }
    }
    Ok(backends)
}

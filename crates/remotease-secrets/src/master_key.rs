//! Where the master passphrase lives.
//!
//! The secrets store is encrypted with a 256-bit passphrase kept beside the
//! data dir (`secrets.key`, mode 0600) or in the OS keychain. [`master_key`]
//! resolves it at boot: read in backend preference order, generate once when
//! nothing has it, write through to every backend that proved empty.
//!
//! The passphrase is itself secret material: it is never logged, never put
//! in an argument vector or environment variable, and backend errors are
//! reported by backend `name()` only — never with key contents.

use std::path::{Path, PathBuf};

use secrecy::{ExposeSecret, SecretString};

use crate::SecretsError;

/// One place the master passphrase can live. `get` returns `Ok(None)` when
/// the backend holds no key; `put` returns `Ok(true)` when it stored `key`,
/// `Ok(false)` when the backend is unavailable (rather than broken).
pub trait KeyBackend: Send + Sync {
    fn get(&self) -> Result<Option<SecretString>, SecretsError>;
    /// Store `key`; `Ok(true)` if it took, `Ok(false)` if the backend is
    /// unavailable.
    fn put(&self, key: &SecretString) -> Result<bool, SecretsError>;
    fn name(&self) -> &'static str;
}

/// Distinguishes temp files written by concurrent `put`s in one process.
static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn hard_links_unsupported(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
    )
}

/// The `secrets.key` file backend — the pre-keychain behavior: a
/// `create_new` write at mode 0600, trimmed on read, never overwritten.
pub struct FileBackend {
    path: PathBuf,
}

impl FileBackend {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl KeyBackend for FileBackend {
    fn get(&self) -> Result<Option<SecretString>, SecretsError> {
        match std::fs::read_to_string(&self.path) {
            // A blank file (a crash mid-write, a stray `touch`) is damage, not
            // a key: using "" would silently encrypt the store under an empty
            // passphrase. Fail closed and leave the file for the operator.
            Ok(existing) if existing.trim().is_empty() => {
                Err(SecretsError::BlankKeyFile(self.path.display().to_string()))
            }
            Ok(existing) => Ok(Some(SecretString::from(existing.trim().to_owned()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(SecretsError::Io(e)),
        }
    }

    fn put(&self, key: &SecretString) -> Result<bool, SecretsError> {
        use std::io::Write;

        let open = |path: &Path| {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(path)
        };

        // Write the whole key to a private temp file, then publish it with a
        // hard link, which fails if `secrets.key` exists. Readers (a second
        // process starting at the same moment) therefore see either no file
        // or the complete key, never an empty or half-written one, and an
        // existing key is never overwritten.
        let tmp = self.path.with_file_name(format!(
            ".secrets.key.{}.{}.tmp",
            std::process::id(),
            TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut f = open(&tmp).map_err(SecretsError::Io)?;
        let written = f
            .write_all(key.expose_secret().as_bytes())
            .and_then(|()| f.sync_all());
        drop(f);
        let published = written.and_then(|()| std::fs::hard_link(&tmp, &self.path));
        let _ = std::fs::remove_file(&tmp);
        match published {
            Ok(()) => Ok(true),
            // An existing secrets.key wins: never overwrite a key that may
            // still unlock the store.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            // Filesystems without hard links: fall back to a direct create.
            Err(e) if hard_links_unsupported(&e) => {
                let mut f = match open(&self.path) {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
                    Err(e) => return Err(SecretsError::Io(e)),
                };
                f.write_all(key.expose_secret().as_bytes())?;
                Ok(true)
            }
            Err(e) => Err(SecretsError::Io(e)),
        }
    }

    fn name(&self) -> &'static str {
        "file"
    }
}

/// The OS keychain backend: entry `dev.remotease` / `master-key` via the
/// `keyring` crate (macOS Keychain, Windows Credential Manager, Secret
/// Service on Linux). Holds only the master passphrase — never a stored
/// secret's material.
#[cfg(feature = "keychain")]
pub struct OsKeychain {
    service: &'static str,
}

#[cfg(feature = "keychain")]
impl OsKeychain {
    const USER: &'static str = "master-key";

    fn entry(&self) -> Result<keyring::Entry, SecretsError> {
        keyring::Entry::new(self.service, Self::USER).map_err(SecretsError::Keychain)
    }
}

#[cfg(feature = "keychain")]
impl KeyBackend for OsKeychain {
    fn get(&self) -> Result<Option<SecretString>, SecretsError> {
        let entry = self.entry()?;
        match entry.get_password() {
            Ok(s) => Ok(Some(SecretString::from(s))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(SecretsError::Keychain(e)),
        }
    }

    fn put(&self, key: &SecretString) -> Result<bool, SecretsError> {
        // A failing entry() means no usable credential store — treat as
        // unavailable so `master_key` falls through to the next backend.
        let Ok(entry) = self.entry() else {
            return Ok(false);
        };
        match entry.set_password(key.expose_secret()) {
            Ok(()) => Ok(true),
            Err(
                keyring::Error::NoEntry
                | keyring::Error::NoStorageAccess(_)
                | keyring::Error::PlatformFailure(_),
            ) => Ok(false),
            Err(e) => Err(SecretsError::Keychain(e)),
        }
    }

    fn name(&self) -> &'static str {
        "keychain"
    }
}

/// The OS keychain backend when this build can provide one — the `keychain`
/// feature on a non-wasm target — else `None`.
#[cfg(feature = "keychain")]
pub fn os_keychain() -> Option<OsKeychain> {
    #[cfg(target_arch = "wasm32")]
    {
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(OsKeychain {
            service: "dev.remotease",
        })
    }
}

/// Resolve the master key for `data_dir`: read order is `backends` order
/// (keychain → file when both are listed); the first `get()` returning
/// `Some` wins — later backends are never consulted again, so a decrypt
/// failure downstream surfaces as a boot error rather than being retried
/// with another backend's key. `get` errors are warned and skipped so one
/// broken backend cannot block boot. A key read from a later backend is
/// promoted into earlier backends that proved empty — how a `secrets.key`
/// install migrates into the keychain — while errored backends are never
/// written (they may hold a key we failed to read).
///
/// When nothing holds a key, one is generated and `put` into every backend
/// that proved empty (best-effort, warned on failure) — never into one
/// whose `get` errored: it may hold a key that could not be read, and
/// backends like [`OsKeychain`] overwrite on `put`. If no backend persists
/// it the call errors with [`SecretsError::NoPersistentBackend`]: returning
/// the key would encrypt the store under an ephemeral passphrase the next
/// boot cannot resolve. An empty `backends` slice means generate-only —
/// nothing is persisted (tests).
pub fn master_key(dir: &Path, backends: &[&dyn KeyBackend]) -> Result<SecretString, SecretsError> {
    let mut empty: Vec<&dyn KeyBackend> = Vec::new();
    let mut damaged: Option<SecretsError> = None;
    for backend in backends {
        match backend.get() {
            Ok(Some(key)) => {
                tracing::debug!(backend = backend.name(), "master key: read");
                for preferred in &empty {
                    match preferred.put(&key) {
                        Ok(true) => {
                            tracing::debug!(backend = preferred.name(), "master key: migrated");
                        }
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!(backend = preferred.name(), error = %e, "secrets backend migration write failed; continuing");
                        }
                    }
                }
                return Ok(key);
            }
            Ok(None) => empty.push(*backend),
            Err(e) => {
                // debug, not warn: on a headless box the desktop keychain is simply
                // absent and the file backend takes over — a normal first run.
                // Damage (a blank key file) is the exception: remember it so a
                // boot that ends with nowhere to store a key says why.
                tracing::debug!(backend = backend.name(), error = %e, "secrets backend read failed; trying next");
                if matches!(e, SecretsError::BlankKeyFile(_)) && damaged.is_none() {
                    damaged = Some(e);
                }
            }
        }
    }

    tracing::debug!(data_dir = %dir.display(), "master key: generating");
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    let key: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let secret = SecretString::from(key);

    let mut persisted = false;
    for backend in &empty {
        match backend.put(&secret) {
            Ok(true) => {
                persisted = true;
                tracing::debug!(backend = backend.name(), "master key: stored");
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(backend = backend.name(), error = %e, "secrets backend write failed; continuing");
            }
        }
    }
    if !persisted && !backends.is_empty() {
        // Another process may have won the race to create the key between our
        // read and our write (`serve` and a CLI command starting together on
        // a fresh data dir). Its key is complete — `put` publishes atomically
        // — so adopt it instead of failing the boot.
        for backend in &empty {
            if let Ok(Some(key)) = backend.get() {
                tracing::debug!(
                    backend = backend.name(),
                    "master key: adopted a concurrent boot's key"
                );
                return Ok(key);
            }
        }
        return Err(damaged.unwrap_or(SecretsError::NoPersistentBackend));
    }
    Ok(secret)
}

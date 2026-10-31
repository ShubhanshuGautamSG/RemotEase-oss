//! Age-encrypted secret store for the Remotease platform.
//!
//! Secret material never leaves this crate: capabilities and apps hold only
//! opaque [`SecretRef`] strings. Decryption ([`SecretStore::resolve`]) is
//! compiled in only under the `resolver` feature, which may be enabled solely
//! by `remotease-ssh` and `remotease-platform-caps`.
//! This crate's tests enable the feature via a dev-dependency
//! self-reference, so `cargo test` covers it.
//!
//! [`SecretStore`] performs synchronous file I/O and the scrypt passphrase KDF
//! on `open`/`persist` — blocking work. On a tokio runtime, run every call
//! inside `tokio::task::spawn_blocking` (the store is `Send`); the platform
//! forbids blocking calls on the runtime.

mod master_key;
mod store;

pub use master_key::{FileBackend, KeyBackend, master_key};
#[cfg(feature = "keychain")]
pub use master_key::{OsKeychain, os_keychain};
pub use secrecy::{ExposeSecret, SecretString};
#[cfg(feature = "test-hooks")]
pub use store::test_hooks;
pub use store::{SecretKind, SecretMeta, SecretRef, SecretStore, SecretsError};

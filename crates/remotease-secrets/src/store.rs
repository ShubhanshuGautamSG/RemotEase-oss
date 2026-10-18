use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const STORE_FILE_NAME: &str = "secrets.age";
const LOCK_FILE_NAME: &str = "secrets.age.lock";
const TMP_FILE_NAME: &str = "secrets.age.tmp";

/// Opaque reference to a secret, e.g. `password:01JZK4...`.
/// Callers and capabilities only ever see this string — never the material.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretRef(pub String);

impl std::fmt::Display for SecretRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    Password,
    SshKey,
    Token,
}

impl SecretKind {
    fn as_str(self) -> &'static str {
        match self {
            SecretKind::Password => "password",
            SecretKind::SshKey => "ssh_key",
            SecretKind::Token => "token",
        }
    }
}

/// Metadata about a stored secret. Never contains material.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretMeta {
    pub secret_ref: SecretRef,
    pub kind: SecretKind,
    /// Unix timestamp (seconds).
    pub created_at: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    #[error("secret not found: {0}")]
    NotFound(String),
    #[error("failed to open secrets store (wrong passphrase or corrupt blob)")]
    Decrypt,
    #[error("secrets store is corrupt: {0}")]
    Corrupt(String),
    #[error("encryption failed")]
    Encrypt,
    #[error(
        "the master key file {0} is blank or damaged: restore it from a backup, \
         or delete it to start a new store"
    )]
    BlankKeyFile(String),
    #[error("secrets store is already open in another SecretStore instance or process")]
    Locked,
    #[error(
        "no configured secrets backend could persist a generated master key — \
         refusing to boot under an ephemeral passphrase"
    )]
    NoPersistentBackend,
    #[error("io error on secrets store: {0}")]
    Io(#[from] std::io::Error),
    #[cfg(feature = "keychain")]
    #[error("os keychain error: {0}")]
    Keychain(#[from] keyring::Error),
}

type Result<T> = std::result::Result<T, SecretsError>;

/// Index inside the encrypted blob. Deliberately not `Debug`: it holds material.
#[derive(Serialize, Deserialize, Default)]
struct Index {
    secrets: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    kind: SecretKind,
    created_at: u64,
    /// Base64-encoded material; scrubbed on drop.
    material_b64: Zeroizing<String>,
}

/// Age-encrypted secret store. One file (`secrets.age`) holds the whole index;
/// the passphrase encrypts it. Secret material only leaves the store through
/// `resolve`, which is compiled in only under the `resolver` feature.
///
/// # Blocking
///
/// Every method performs synchronous file I/O and, on `open`/`persist`, the
/// scrypt passphrase KDF — all blocking work. On a tokio runtime every call
/// MUST run inside `tokio::task::spawn_blocking` (or a dedicated blocking
/// thread); the store is `Send` so it can be moved into such closures.
///
/// # Concurrency
///
/// `open` takes an exclusive lock on `dir/secrets.age.lock`, released on drop.
/// A second `SecretStore` on the same directory — in this process or another —
/// fails with [`SecretsError::Locked`] instead of silently losing updates.
pub struct SecretStore {
    path: PathBuf,
    passphrase: SecretString,
    /// Interior-mutable so `put`/`delete` work through the `Arc<SecretStore>`
    /// handles capabilities receive in `CallCtx`. Never hold the lock across
    /// a `persist` call: `persist` locks internally.
    index: Mutex<Index>,
    /// Serializes `persist`: snapshot, encrypt, write and rename happen under
    /// it, so concurrent writers can neither interleave on the temp file nor
    /// land an older snapshot after a newer one (lost update).
    write_lock: Mutex<()>,
    _lock: fs::File,
}

impl SecretStore {
    /// Open (or create) the store at `dir/secrets.age`.
    ///
    /// Errors — never panics — when the file exists but the passphrase does
    /// not decrypt it, or when another store already holds the directory's
    /// lock.
    ///
    /// Blocking: performs fs I/O and a scrypt KDF; run via `spawn_blocking`
    /// when on an async runtime.
    pub fn open(dir: &Path, passphrase: &SecretString) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let lock = lock_store(dir)?;
        let path = dir.join(STORE_FILE_NAME);
        let (index, fresh) = if path.exists() {
            let blob = fs::read(&path)?;
            let plaintext = decrypt(&blob, passphrase).map_err(|_| SecretsError::Decrypt)?;
            (
                serde_json::from_slice(&plaintext)
                    .map_err(|e| SecretsError::Corrupt(e.to_string()))?,
                false,
            )
        } else {
            (Index::default(), true)
        };
        let store = SecretStore {
            path,
            passphrase: passphrase.clone(),
            index: Mutex::new(index),
            write_lock: Mutex::new(()),
            _lock: lock,
        };
        // Persist immediately so the file exists on disk (mode 0600) and a
        // later open with the wrong passphrase fails.
        if fresh {
            store.persist()?;
        }
        Ok(store)
    }

    /// Store `material`, returning its opaque reference.
    ///
    /// Blocking: persists the index (encrypt + fs write); run via
    /// `spawn_blocking` when on an async runtime. On a persist error the
    /// in-memory index is rolled back, so a failed `put` stays invisible to
    /// `list`/`resolve`.
    pub fn put(&self, kind: SecretKind, material: &[u8]) -> Result<SecretRef> {
        let r = SecretRef(format!("{}:{}", kind.as_str(), ulid::Ulid::new()));
        self.index
            .lock()
            .expect("index lock poisoned")
            .secrets
            .insert(
                r.0.clone(),
                Entry {
                    kind,
                    created_at: now_unix(),
                    material_b64: Zeroizing::new(
                        base64::engine::general_purpose::STANDARD.encode(material),
                    ),
                },
            );
        if let Err(e) = self.persist() {
            self.index
                .lock()
                .expect("index lock poisoned")
                .secrets
                .remove(&r.0);
            return Err(e);
        }
        Ok(r)
    }

    /// Metadata for every stored secret. Contains no material.
    pub fn list(&self) -> Vec<SecretMeta> {
        self.index
            .lock()
            .expect("index lock poisoned")
            .secrets
            .iter()
            .map(|(r, e)| SecretMeta {
                secret_ref: SecretRef(r.clone()),
                kind: e.kind,
                created_at: e.created_at,
            })
            .collect()
    }

    /// Remove a secret. Subsequent `resolve` on the ref errors.
    ///
    /// Blocking: persists the index; run via `spawn_blocking` when on an
    /// async runtime. On a persist error the entry is restored, keeping the
    /// in-memory index identical to the last durable state on disk.
    pub fn delete(&self, r: &SecretRef) -> Result<()> {
        let Some(entry) = self
            .index
            .lock()
            .expect("index lock poisoned")
            .secrets
            .remove(&r.0)
        else {
            return Err(SecretsError::NotFound(r.0.clone()));
        };
        if let Err(e) = self.persist() {
            self.index
                .lock()
                .expect("index lock poisoned")
                .secrets
                .insert(r.0.clone(), entry);
            return Err(e);
        }
        Ok(())
    }

    /// Resolve a reference to its material. The only way secret bytes leave
    /// this crate — available only to crates that enable the `resolver`
    /// feature (remotease-ssh, remotease-app-vps). In-memory decode only;
    /// safe to call inline.
    #[cfg(feature = "resolver")]
    pub fn resolve(&self, r: &SecretRef) -> Result<Zeroizing<Vec<u8>>> {
        let index = self.index.lock().expect("index lock poisoned");
        let entry = index
            .secrets
            .get(&r.0)
            .ok_or_else(|| SecretsError::NotFound(r.0.clone()))?;
        let material = base64::engine::general_purpose::STANDARD
            .decode(entry.material_b64.as_str())
            .map_err(|e| SecretsError::Corrupt(e.to_string()))?;
        Ok(Zeroizing::new(material))
    }

    /// Encrypt the full index and write it atomically (temp file + rename)
    /// so an interrupted write never leaves a truncated `secrets.age`.
    fn persist(&self) -> Result<()> {
        // Taken before the snapshot: whoever persists last writes the newest
        // state, and nobody else touches the temp file meanwhile.
        let _writer = self.write_lock.lock().expect("write lock poisoned");
        let plaintext = {
            let index = self.index.lock().expect("index lock poisoned");
            Zeroizing::new(
                serde_json::to_vec(&*index).map_err(|e| SecretsError::Corrupt(e.to_string()))?,
            )
        };
        let blob = encrypt(plaintext.as_slice(), &self.passphrase)?;
        let tmp = self.path.with_file_name(TMP_FILE_NAME);
        write_private(&tmp, &blob)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Create `dir/secrets.age.lock` and take an exclusive lock on it; the
/// returned handle must be held for the store's lifetime. Uses a sidecar
/// file rather than locking `secrets.age` itself so the lock survives the
/// rename swap in `persist`.
fn lock_store(dir: &Path) -> Result<fs::File> {
    let file = create_private(&dir.join(LOCK_FILE_NAME))?;
    file.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => SecretsError::Locked,
        std::fs::TryLockError::Error(e) => SecretsError::Io(e),
    })?;
    Ok(file)
}

fn encrypt(plaintext: &[u8], passphrase: &SecretString) -> Result<Vec<u8>> {
    let encryptor = age::Encryptor::with_user_passphrase(passphrase.clone());
    let mut out = Vec::new();
    let mut w = encryptor
        .wrap_output(&mut out)
        .map_err(|_| SecretsError::Encrypt)?;
    w.write_all(plaintext)?;
    w.finish()?;
    Ok(out)
}

fn decrypt(blob: &[u8], passphrase: &SecretString) -> Result<Zeroizing<Vec<u8>>> {
    let decryptor = age::Decryptor::new(blob).map_err(|_| SecretsError::Decrypt)?;
    if !decryptor.is_scrypt() {
        return Err(SecretsError::Corrupt(
            "not a passphrase-encrypted blob".into(),
        ));
    }
    let identity = age::scrypt::Identity::new(passphrase.clone());
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|_| SecretsError::Decrypt)?;
    let mut out = Vec::new();
    reader.read_to_end(&mut out)?;
    Ok(Zeroizing::new(out))
}

#[cfg(unix)]
fn create_private(path: &Path) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    Ok(fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> Result<fs::File> {
    Ok(fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes)?;
    Ok(())
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SecretStore>();
};

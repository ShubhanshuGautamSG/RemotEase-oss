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

/// Test-only synchronization hooks for `persist()`. Feature-gated (not
/// `#[cfg(test)]`) so the crate's own `tests/` integration binaries — which
/// link the library compiled as an ordinary dependency, not with `cfg(test)`
/// active — can reach them; see the `test-hooks` feature and the self
/// dev-dependency in `Cargo.toml` (same trick already used for `resolver`).
#[cfg(feature = "test-hooks")]
pub mod test_hooks {
    use std::cell::Cell;
    use std::sync::{Arc, Barrier, Condvar, Mutex};

    thread_local! {
        static FORCE_PERSIST_FAILURE: Cell<bool> = const { Cell::new(false) };
    }

    /// Marks every `persist()` call driven from *this* thread as one that
    /// must be forced to fail by the [`PersistFailpoint`] attached to the
    /// store. Pins the failure to a specific `put`/`delete` call (by the
    /// thread that drives it) instead of relying on which of several racing
    /// threads happens to reach `persist()` first.
    pub fn force_persist_failure_on_this_thread() {
        FORCE_PERSIST_FAILURE.with(|c| c.set(true));
    }

    pub(crate) fn thread_is_forced_to_fail() -> bool {
        FORCE_PERSIST_FAILURE.with(|c| c.get())
    }

    /// Lets a test force exactly one concurrent `persist()` call to fail
    /// while deterministically controlling the interleaving against a
    /// second, concurrent, successful `persist()` call:
    ///
    /// - `wait_for_arrival` rendezvous-points every participant *before* any
    ///   of them proceeds to the real write, so every participant's
    ///   in-memory index mutation (which happens before `persist()` is
    ///   called) is guaranteed visible to whichever persist snapshot runs
    ///   first — including a mutation that the forced failure is about to
    ///   roll back.
    /// - `wait_for_success` / `signal_success` ensure the forced failure
    ///   does not return — and therefore its caller does not roll back —
    ///   until the other participant's persist has durably landed on disk.
    ///   Without this, the rollback could race the still-in-flight
    ///   successful write instead of racing a *completed* one.
    #[derive(Clone)]
    pub struct PersistFailpoint {
        arrival_barrier: Arc<Barrier>,
        success_signal: Arc<(Mutex<bool>, Condvar)>,
    }

    impl PersistFailpoint {
        /// `parties`: the number of concurrent `persist()` calls expected to
        /// rendezvous at `wait_for_arrival` before any of them proceeds.
        pub fn new(parties: usize) -> Self {
            Self {
                arrival_barrier: Arc::new(Barrier::new(parties)),
                success_signal: Arc::new((Mutex::new(false), Condvar::new())),
            }
        }

        pub(crate) fn wait_for_arrival(&self) {
            self.arrival_barrier.wait();
        }

        pub(crate) fn wait_for_success(&self) {
            let (lock, cvar) = &*self.success_signal;
            let mut done = lock.lock().expect("success signal lock poisoned");
            while !*done {
                done = cvar.wait(done).expect("success signal lock poisoned");
            }
        }

        pub(crate) fn signal_success(&self) {
            let (lock, cvar) = &*self.success_signal;
            *lock.lock().expect("success signal lock poisoned") = true;
            cvar.notify_all();
        }
    }
}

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
    /// Test-only: when set, `persist()` rendezvous through it instead of
    /// going straight for `write_lock`. See [`test_hooks`].
    #[cfg(feature = "test-hooks")]
    persist_failpoint: Option<test_hooks::PersistFailpoint>,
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
            #[cfg(feature = "test-hooks")]
            persist_failpoint: None,
        };
        // Persist immediately so the file exists on disk (mode 0600) and a
        // later open with the wrong passphrase fails.
        if fresh {
            store.persist()?;
        }
        Ok(store)
    }

    /// Like [`open`](Self::open), but attaches a [`test_hooks::PersistFailpoint`]
    /// to the store *after* the initial (fresh-store) persist above, so a
    /// test's barrier/party count only has to account for the `persist()`
    /// calls it itself drives via `put`/`delete`.
    #[cfg(feature = "test-hooks")]
    pub fn open_with_persist_failpoint(
        dir: &Path,
        passphrase: &SecretString,
        failpoint: test_hooks::PersistFailpoint,
    ) -> Result<Self> {
        let mut store = Self::open(dir, passphrase)?;
        store.persist_failpoint = Some(failpoint);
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
            // The rollback above only fixes the in-memory index. A
            // *concurrent* persist that ran while our (now rolled-back)
            // entry was still in the index may already have captured it in
            // a snapshot that landed durably — see
            // `reconcile_after_rollback`'s doc comment. Re-persist the
            // now-correct index so the durable snapshot catches up; this
            // bypasses the test-hooks failpoint on purpose (it is not a
            // fresh `put`/`delete`, just a best-effort durability fixup).
            self.reconcile_after_rollback();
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
            // See the matching comment in `put`: fix up the durable snapshot
            // after the in-memory rollback above, bypassing the failpoint.
            self.reconcile_after_rollback();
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
    ///
    /// # Concurrency
    ///
    /// `put`/`delete` mutate the in-memory index, release the index mutex,
    /// then call this. Between that mutation and `write_locked` below taking
    /// `write_lock`, a *different* thread's `write_locked` call can run to
    /// completion and durably capture the just-mutated (but not yet
    /// committed-or-rolled-back) entry. If our own attempt then fails and we
    /// roll the mutation back, that rollback only fixes the in-memory index
    /// — the other thread's already-durable snapshot still has the entry.
    /// `put`/`delete` close this gap by calling `reconcile_after_rollback`
    /// right after rolling back, so the durable snapshot catches up with the
    /// corrected index. See `reconcile_after_rollback`'s doc comment for why
    /// that call deliberately bypasses the failpoint below instead of
    /// recursing through `persist`.
    fn persist(&self) -> Result<()> {
        #[cfg(feature = "test-hooks")]
        if let Some(fp) = &self.persist_failpoint {
            // Rendezvous before touching write_lock: guarantees every
            // participant's index mutation already landed, so whichever
            // persist wins the race below can capture state another
            // participant is about to roll back.
            fp.wait_for_arrival();
            if test_hooks::thread_is_forced_to_fail() {
                // Don't return (and thus don't let the caller roll back)
                // until the other participant's write is durably on disk.
                fp.wait_for_success();
                return Err(SecretsError::Io(std::io::Error::other(
                    "forced failure injected by test_hooks::PersistFailpoint",
                )));
            }
        }

        self.write_locked()
    }

    /// The actual snapshot-encrypt-write-rename, serialized by `write_lock`:
    /// whoever acquires it last snapshots (and durably writes) the newest
    /// index state, and nobody else touches the temp file meanwhile.
    ///
    /// Deliberately **not** gated by the test-hooks failpoint — unlike
    /// `persist`, which is. Two callers reach this: `persist` itself (after
    /// the failpoint lets a non-forced call through), and
    /// `reconcile_after_rollback` (always, bypassing the failpoint). See
    /// `reconcile_after_rollback` for why the bypass is required.
    fn write_locked(&self) -> Result<()> {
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

        #[cfg(feature = "test-hooks")]
        if let Some(fp) = &self.persist_failpoint {
            fp.signal_success();
        }

        Ok(())
    }

    /// Best-effort durability fixup run by `put`/`delete` immediately after
    /// rolling back a failed mutation: re-snapshots and re-writes the
    /// (now-corrected) index, so a concurrent persist that raced ahead and
    /// captured the about-to-be-rolled-back entry gets overwritten by a
    /// fresher, correct snapshot — see `persist`'s "Concurrency" doc.
    ///
    /// Always reads the index fresh under `write_locked`'s own lock, so
    /// regardless of acquisition order against any other concurrent
    /// `write_locked` call, whichever one runs *last* wins and leaves the
    /// disk agreeing with the live index — the same "last writer wins"
    /// property `write_lock` already gives ordinary concurrent persists.
    ///
    /// Calls `write_locked` directly instead of `persist`: `persist`'s
    /// failpoint rendezvous expects exactly as many `persist()` calls as the
    /// test drives (`PersistFailpoint::new(parties)`); routing this fixup
    /// through `persist` would add an extra, unplanned rendezvous that no
    /// other thread is waiting at, deadlocking forever on
    /// `Barrier::wait`. The failpoint is test-only instrumentation for
    /// `persist`'s ordinary path, not for this recovery path, so bypassing
    /// it here is correct, not a hole: in production (no `persist_failpoint`
    /// attached) `persist` and `write_locked` behave identically.
    ///
    /// Errors here are swallowed: the caller already has the original
    /// persist error to return, and there is nothing more productive to do
    /// if even this best-effort retry can't reach disk (e.g. disk still
    /// full) — the in-memory index, at least, is already correct.
    fn reconcile_after_rollback(&self) {
        if let Err(e) = self.write_locked() {
            tracing::error!(
                error = %e,
                "secret store: durability reconcile after rollback failed; \
                 disk may still disagree with the in-memory index until the \
                 next successful persist"
            );
        }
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

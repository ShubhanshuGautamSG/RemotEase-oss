use std::sync::Mutex;

use remotease_secrets::{
    ExposeSecret, FileBackend, KeyBackend, SecretString, SecretsError, master_key,
};
use tempfile::tempdir;

/// In-memory `KeyBackend` fake — tests never touch a real OS keychain.
struct MemBackend {
    cell: Mutex<Option<String>>,
    broken: bool,
}

impl MemBackend {
    fn new() -> Self {
        Self {
            cell: Mutex::new(None),
            broken: false,
        }
    }

    fn seeded(key: &str) -> Self {
        Self {
            cell: Mutex::new(Some(key.to_owned())),
            broken: false,
        }
    }

    fn broken() -> Self {
        Self {
            cell: Mutex::new(None),
            broken: true,
        }
    }

    fn held(&self) -> Option<String> {
        self.cell.lock().unwrap().clone()
    }
}

impl KeyBackend for MemBackend {
    fn get(&self) -> Result<Option<SecretString>, SecretsError> {
        if self.broken {
            return Err(SecretsError::Corrupt("mem backend is broken".into()));
        }
        Ok(self.held().map(SecretString::from))
    }

    fn put(&self, key: &SecretString) -> Result<bool, SecretsError> {
        if self.broken {
            return Ok(false);
        }
        *self.cell.lock().unwrap() = Some(key.expose_secret().to_owned());
        Ok(true)
    }

    fn name(&self) -> &'static str {
        "mem"
    }
}

#[test]
fn file_backend_round_trip() {
    let dir = tempdir().unwrap();
    let backend = FileBackend::new(dir.path().join("secrets.key"));

    assert!(backend.get().unwrap().is_none());
    assert!(backend.put(&SecretString::from("aa".to_owned())).unwrap());
    let got = backend.get().unwrap().unwrap();
    assert_eq!(got.expose_secret(), "aa");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("secrets.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn master_key_prefers_keychain() {
    let dir = tempdir().unwrap();
    let keychain = MemBackend::seeded("k");
    let file = FileBackend::new(dir.path().join("secrets.key"));
    file.put(&SecretString::from("f".to_owned())).unwrap();

    let key = master_key(dir.path(), &[&keychain, &file]).unwrap();
    assert_eq!(key.expose_secret(), "k");
}

#[test]
fn master_key_falls_back_to_file_when_keychain_broken() {
    let dir = tempdir().unwrap();
    let keychain = MemBackend::broken();
    let file = FileBackend::new(dir.path().join("secrets.key"));
    file.put(&SecretString::from("f".to_owned())).unwrap();

    let key = master_key(dir.path(), &[&keychain, &file]).unwrap();
    assert_eq!(key.expose_secret(), "f");
}

#[test]
fn master_key_write_through() {
    let dir = tempdir().unwrap();
    let keychain = MemBackend::new();
    let file = FileBackend::new(dir.path().join("secrets.key"));

    let key = master_key(dir.path(), &[&keychain, &file]).unwrap();
    assert_eq!(key.expose_secret().len(), 64);
    assert!(key.expose_secret().chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(keychain.held().as_deref(), Some(key.expose_secret()));
    let from_file = file.get().unwrap().unwrap();
    assert_eq!(from_file.expose_secret(), key.expose_secret());
}

#[test]
fn master_key_generate_only() {
    let dir = tempdir().unwrap();

    let key = master_key(dir.path(), &[]).unwrap();
    assert_eq!(key.expose_secret().len(), 64);
    assert!(key.expose_secret().chars().all(|c| c.is_ascii_hexdigit()));
    assert!(!dir.path().join("secrets.key").exists());
}

/// A key read from a later backend is promoted into earlier backends that
/// proved empty — the mechanism that migrates a `secrets.key`-era install
/// into the keychain under `auto` or `keychain`.
#[test]
fn master_key_promotes_read_key_into_empty_earlier_backends() {
    let dir = tempdir().unwrap();
    let keychain = MemBackend::new();
    let file = FileBackend::new(dir.path().join("secrets.key"));
    file.put(&SecretString::from("f".to_owned())).unwrap();

    let key = master_key(dir.path(), &[&keychain, &file]).unwrap();
    assert_eq!(key.expose_secret(), "f");
    assert_eq!(
        keychain.held().as_deref(),
        Some("f"),
        "the file's key migrates into the empty keychain"
    );
}

/// `get` always errors; `put` accepts and records — used to prove a
/// backend that could not be read is never written during migration.
struct UnreadableBackend {
    puts: Mutex<Vec<String>>,
}

impl KeyBackend for UnreadableBackend {
    fn get(&self) -> Result<Option<SecretString>, SecretsError> {
        Err(SecretsError::Corrupt("unreadable".into()))
    }

    fn put(&self, key: &SecretString) -> Result<bool, SecretsError> {
        self.puts
            .lock()
            .unwrap()
            .push(key.expose_secret().to_owned());
        Ok(true)
    }

    fn name(&self) -> &'static str {
        "unreadable"
    }
}

/// A backend whose `get` errored is never promoted into: it may hold a
/// key that could not be read, and overwriting it would strand whatever
/// that key unlocks.
#[test]
fn master_key_never_writes_into_an_errored_backend() {
    let dir = tempdir().unwrap();
    let unreadable = UnreadableBackend {
        puts: Mutex::new(Vec::new()),
    };
    let file = FileBackend::new(dir.path().join("secrets.key"));
    file.put(&SecretString::from("f".to_owned())).unwrap();

    let key = master_key(dir.path(), &[&unreadable, &file]).unwrap();
    assert_eq!(key.expose_secret(), "f");
    assert!(
        unreadable.puts.lock().unwrap().is_empty(),
        "a backend that failed get() must not receive the migrated key"
    );
}

/// The same rule holds on the generation path: a backend whose `get()`
/// errored may still hold the real passphrase, and `OsKeychain::put`
/// overwrites — writing the generated key into it would clobber that key
/// and strand the store it unlocks. Generated keys go only to backends
/// that proved empty.
#[test]
fn master_key_generation_never_writes_into_an_errored_backend() {
    let dir = tempdir().unwrap();
    let unreadable = UnreadableBackend {
        puts: Mutex::new(Vec::new()),
    };
    let file = FileBackend::new(dir.path().join("secrets.key"));

    let key = master_key(dir.path(), &[&unreadable, &file]).unwrap();
    assert_eq!(
        file.get().unwrap().unwrap().expose_secret(),
        key.expose_secret()
    );
    assert!(
        unreadable.puts.lock().unwrap().is_empty(),
        "a backend that failed get() must not receive the generated key"
    );
}

/// When the only backend both fails `get()` and cannot be confirmed empty,
/// nothing may persist the generated key: `put` on it could clobber a real
/// passphrase, so the boot errors rather than write blind.
#[test]
fn master_key_errors_instead_of_writing_a_maybe_occupied_backend() {
    let dir = tempdir().unwrap();
    let unreadable = UnreadableBackend {
        puts: Mutex::new(Vec::new()),
    };

    let err = master_key(dir.path(), &[&unreadable]).unwrap_err();
    assert!(
        matches!(err, SecretsError::NoPersistentBackend),
        "expected NoPersistentBackend, got: {err}"
    );
    assert!(
        unreadable.puts.lock().unwrap().is_empty(),
        "the unreadable backend must not receive the generated key"
    );
}

/// A generated key no backend persists must not boot: returning it would
/// encrypt the store under an ephemeral passphrase the next boot cannot
/// resolve — every subsequent open would fail decrypt.
#[test]
fn master_key_errors_when_no_backend_persists() {
    let dir = tempdir().unwrap();
    let keychain = MemBackend::broken();

    let err = master_key(dir.path(), &[&keychain]).unwrap_err();
    assert!(
        matches!(err, SecretsError::NoPersistentBackend),
        "expected NoPersistentBackend, got: {err}"
    );
}

/// One persist is enough: backends that accept the generated key keep it,
/// and a later broken backend cannot veto the boot.
#[test]
fn master_key_persists_to_available_backends_despite_broken_one() {
    let dir = tempdir().unwrap();
    let keychain = MemBackend::new();
    let broken = MemBackend::broken();
    let file = FileBackend::new(dir.path().join("secrets.key"));

    let key = master_key(dir.path(), &[&keychain, &broken, &file]).unwrap();
    assert_eq!(keychain.held().as_deref(), Some(key.expose_secret()));
    assert_eq!(
        file.get().unwrap().unwrap().expose_secret(),
        key.expose_secret()
    );
}

/// A crash between creating `secrets.key` and writing it leaves an empty
/// file. That must never be accepted as the passphrase: it would silently
/// encrypt the whole store under "" on every later boot.
#[test]
fn an_empty_or_blank_key_file_is_never_a_passphrase() {
    for junk in ["", "\n", "  \r\n\t "] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("secrets.key");
        std::fs::write(&path, junk).unwrap();
        let backend = FileBackend::new(path.clone());
        assert!(
            !matches!(backend.get(), Ok(Some(_))),
            "{junk:?} was read as a key"
        );
        let result = master_key(dir.path(), &[&backend]);
        assert!(
            result.is_err(),
            "boot must fail closed on a blank key file, not use {junk:?}"
        );
        // And the damaged file is left for the operator, not overwritten.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), junk);
    }
}

/// `serve` and a CLI command can both start on a fresh data dir at the same
/// moment. Whoever loses the race must adopt the winner's complete key — not
/// read a half-written file, and not fail the boot.
#[test]
fn racing_first_boots_agree_on_one_complete_key() {
    use std::sync::{Arc, Barrier};
    for _ in 0..20 {
        let dir = tempdir().unwrap();
        let path = dir.path().join("secrets.key");
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (path, dir, barrier) =
                    (path.clone(), dir.path().to_path_buf(), barrier.clone());
                std::thread::spawn(move || {
                    let backend = FileBackend::new(path);
                    barrier.wait();
                    master_key(&dir, &[&backend]).map(|k| k.expose_secret().to_owned())
                })
            })
            .collect();
        let keys: Vec<String> = handles
            .into_iter()
            .map(|h| h.join().unwrap().expect("a racing boot must not fail"))
            .collect();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on_disk.trim().len(), 64, "complete key on disk");
        for k in &keys {
            assert_eq!(k, on_disk.trim(), "every boot must use the key on disk");
        }
    }
}

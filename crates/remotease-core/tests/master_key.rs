//! Boot-path coverage for secrets backend selection: the same calls
//! `serve` makes — backend selection, `master_key` to resolve the
//! passphrase, `SecretStore::open` to unlock the store — driven through a
//! tempdir data dir. No real OS keychain is ever exercised: `backends_with`
//! takes the keychain backend as a parameter, so these tests inject a fake
//! (or `None`, what a keychain-less host sees). That keeps the real
//! `dev.remotease` keyring entry out of tests — a host where it exists
//! would otherwise serve its passphrase to `master_key` and print it in a
//! failing assertion.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use remotease_core::config::Config;
use remotease_core::secrets::backends_with;
use remotease_secrets::{
    ExposeSecret, KeyBackend, SecretKind, SecretStore, SecretString, SecretsError, master_key,
};

fn hex_key(byte: u8) -> String {
    let mut s = String::with_capacity(64);
    for _ in 0..32 {
        write!(s, "{byte:02x}").unwrap();
    }
    s
}

/// Injectable stand-in for the OS keychain — `backends_with` lets the
/// tests run the real backend-selection path against it.
#[derive(Clone, Default)]
struct FakeBackend {
    cell: Arc<Mutex<Option<String>>>,
}

impl FakeBackend {
    fn seeded(key: &str) -> Self {
        Self {
            cell: Arc::new(Mutex::new(Some(key.to_owned()))),
        }
    }

    fn held(&self) -> Option<String> {
        self.cell.lock().unwrap().clone()
    }
}

impl KeyBackend for FakeBackend {
    fn get(&self) -> Result<Option<SecretString>, SecretsError> {
        Ok(self.held().map(SecretString::from))
    }

    fn put(&self, key: &SecretString) -> Result<bool, SecretsError> {
        *self.cell.lock().unwrap() = Some(key.expose_secret().to_owned());
        Ok(true)
    }

    fn name(&self) -> &'static str {
        "keychain"
    }
}

fn resolve(cfg: &Config, keychain: Option<FakeBackend>) -> SecretString {
    let backends =
        backends_with(cfg, keychain.map(|k| Box::new(k) as Box<dyn KeyBackend>)).unwrap();
    let refs: Vec<&dyn KeyBackend> = backends.iter().map(|b| b.as_ref()).collect();
    master_key(&cfg.data_dir, &refs).unwrap()
}

/// A `secrets.key` written by an older release must keep unlocking the
/// store it encrypted: the resolved passphrase is the file's bytes, so
/// `SecretStore::open` decrypts the same blob it always did.
#[test]
fn existing_secrets_key_unlocks_same_store() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config::load(Some(&tmp.path().join("config.json")), None).unwrap();
    let key = hex_key(0xab);
    std::fs::write(cfg.data_dir.join("secrets.key"), &key).unwrap();

    let secrets_dir = cfg.data_dir.join("secrets");
    let store = SecretStore::open(&secrets_dir, &SecretString::from(key.clone())).unwrap();
    let secret_ref = store.put(SecretKind::Password, b"hunter2").unwrap();
    drop(store);

    let resolved = resolve(&cfg, None);
    assert_eq!(
        resolved.expose_secret(),
        &key,
        "the pre-existing secrets.key must be the resolved master key"
    );

    let reopened = SecretStore::open(&secrets_dir, &resolved).unwrap();
    assert_eq!(
        reopened
            .list()
            .iter()
            .map(|m| &m.secret_ref)
            .collect::<Vec<_>>(),
        vec![&secret_ref],
        "the store the old key encrypted must decrypt under the resolved key"
    );
}

/// `secrets.backend = "file"` resolves the master key through the file
/// backend only: a fresh data dir gets a generated `secrets.key` and the
/// store opens under it.
#[test]
fn file_backend_boot_generates_key_and_opens_store() {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("config.json");
    std::fs::write(&config_path, r#"{"secrets": {"backend": "file"}}"#).unwrap();
    let cfg = Config::load(Some(&config_path), None).unwrap();

    let backends = backends_with(&cfg, None).unwrap();
    assert_eq!(
        backends.iter().map(|b| b.name()).collect::<Vec<_>>(),
        ["file"]
    );

    let resolved = resolve(&cfg, None);
    assert_eq!(resolved.expose_secret().len(), 64);

    let key_path = cfg.data_dir.join("secrets.key");
    assert_eq!(
        std::fs::read_to_string(&key_path).unwrap(),
        *resolved.expose_secret()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "secrets.key must be mode 0600");
    }

    SecretStore::open(&cfg.data_dir.join("secrets"), &resolved).unwrap();
}

/// `auto` on a keychain host resolves the keychain's key ahead of a
/// pre-existing `secrets.key` — the real selection path, not just the
/// `backend_names` ordering — and the file stays on disk as fallback.
#[test]
fn auto_prefers_keychain_key_over_secrets_key() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config::load(Some(&tmp.path().join("config.json")), None).unwrap();
    let file_key = hex_key(0xf0);
    std::fs::write(cfg.data_dir.join("secrets.key"), &file_key).unwrap();
    let keychain = FakeBackend::seeded(&hex_key(0x0f));

    let resolved = resolve(&cfg, Some(keychain));
    assert_eq!(
        resolved.expose_secret(),
        &hex_key(0x0f),
        "auto must resolve the keychain's key first"
    );
    assert_eq!(
        std::fs::read_to_string(cfg.data_dir.join("secrets.key")).unwrap(),
        file_key,
        "the file's key is not clobbered when the keychain wins"
    );
}

/// A resolved key that does not decrypt the store is the boot error it
/// is: `master_key` returns the first hit only, so the failure is never
/// retried with another backend's key, and nothing mints a fresh key into
/// either backend (which would silently re-encrypt a new store over the
/// locked-out one).
#[test]
fn decrypt_failure_is_never_retried_with_another_backends_key() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config::load(Some(&tmp.path().join("config.json")), None).unwrap();
    let secrets_dir = cfg.data_dir.join("secrets");

    let right = hex_key(0xaa);
    let store = SecretStore::open(&secrets_dir, &SecretString::from(right.clone())).unwrap();
    let secret_ref = store.put(SecretKind::Password, b"hunter2").unwrap();
    drop(store);
    std::fs::write(cfg.data_dir.join("secrets.key"), &right).unwrap();

    // The keychain holds a different passphrase (e.g. synced from another
    // machine). It wins the read order; the file's correct key is never
    // substituted afterwards.
    let wrong = hex_key(0xbb);
    let resolved = resolve(&cfg, Some(FakeBackend::seeded(&wrong)));
    assert_eq!(
        resolved.expose_secret(),
        &wrong,
        "resolution stops at the first hit — no retry with the file's key"
    );

    let err = SecretStore::open(&secrets_dir, &resolved).err().unwrap();
    assert!(
        matches!(err, SecretsError::Decrypt),
        "the wrong key must surface as a decrypt error, got: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(cfg.data_dir.join("secrets.key")).unwrap(),
        right,
        "secrets.key must not be rewritten with a fresh key after the failed decrypt"
    );
    let store = SecretStore::open(&secrets_dir, &SecretString::from(right)).unwrap();
    assert!(
        store.list().iter().any(|m| m.secret_ref == secret_ref),
        "the original store is intact under its own key"
    );
}

/// Under explicit `secrets.backend = "keychain"` the trailing file entry
/// exists only to read a pre-keychain install's `secrets.key` for
/// migration — it must not receive writes. A generated key lands in the
/// keychain alone and never on disk: keychain-only was the ask.
#[test]
fn explicit_keychain_generated_key_stays_off_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("config.json");
    std::fs::write(&config_path, r#"{"secrets": {"backend": "keychain"}}"#).unwrap();
    let cfg = Config::load(Some(&config_path), None).unwrap();

    let keychain = FakeBackend::default();
    let resolved = resolve(&cfg, Some(keychain.clone()));
    assert_eq!(
        keychain.held().as_deref(),
        Some(resolved.expose_secret()),
        "the generated key lands in the keychain"
    );
    assert!(
        !cfg.data_dir.join("secrets.key").exists(),
        "a generated key under explicit keychain must not write secrets.key"
    );
}

/// `auto` keeps the write-through contract the file fallback relies on: a
/// generated key lands in both the keychain and `secrets.key`.
#[test]
fn auto_generated_key_writes_through_to_file() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config::load(Some(&tmp.path().join("config.json")), None).unwrap();

    let keychain = FakeBackend::default();
    let resolved = resolve(&cfg, Some(keychain.clone()));
    assert_eq!(keychain.held().as_deref(), Some(resolved.expose_secret()));
    assert_eq!(
        std::fs::read_to_string(cfg.data_dir.join("secrets.key")).unwrap(),
        *resolved.expose_secret(),
        "auto still persists the generated key to secrets.key"
    );
}

/// An install that flips to `secrets.backend = "keychain"` keeps booting:
/// the file backend is still consulted last, its key resolves, and that
/// key is promoted into the empty keychain — migration, not a fresh key
/// that fails the next decrypt.
#[test]
fn explicit_keychain_migrates_existing_secrets_key() {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("config.json");
    std::fs::write(&config_path, r#"{"secrets": {"backend": "keychain"}}"#).unwrap();
    let cfg = Config::load(Some(&config_path), None).unwrap();
    let key = hex_key(0xcd);
    std::fs::write(cfg.data_dir.join("secrets.key"), &key).unwrap();

    let keychain = FakeBackend::default();
    let resolved = resolve(&cfg, Some(keychain.clone()));
    assert_eq!(
        resolved.expose_secret(),
        &key,
        "the existing secrets.key keeps unlocking the store"
    );
    assert_eq!(
        keychain.held().as_deref(),
        Some(key.as_str()),
        "the file's key is promoted into the empty keychain"
    );
}

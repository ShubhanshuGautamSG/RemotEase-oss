use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use remotease_core::config::Config;
use remotease_core::secrets::backend_names;

// Guards tests that change the process working directory.
static CWD_LOCK: Mutex<()> = Mutex::new(());
// Guards every test that mutates OR READS REMOTEASE_SECRETS_BACKEND —
// Config::load reads it, so each Config::load caller holds the lock to
// keep env mutation from racing a reader.
static ENV_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn load_missing_file_returns_defaults_and_generates_token() {
    let _guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");

    let cfg = Config::load(Some(&path), None).unwrap();

    assert_eq!(
        cfg.bind,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7480)
    );
    assert!(
        cfg.session_token.len() >= 32,
        "session_token should be at least 32 chars, got {:?}",
        cfg.session_token
    );
    assert_eq!(cfg.data_dir, tmp.path());
}

#[test]
fn second_load_reuses_persisted_token() {
    let _guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");

    let first = Config::load(Some(&path), None).unwrap();
    assert!(path.exists(), "load should persist the generated config");

    let second = Config::load(Some(&path), None).unwrap();
    assert_eq!(first.session_token, second.session_token);
}

#[test]
fn data_dir_override_locates_config_in_data_dir() {
    let _guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("remotease-data");

    let cfg = Config::load(None, Some(&data_dir)).unwrap();

    assert_eq!(cfg.data_dir, data_dir);
    assert!(
        data_dir.join("config.json").is_file(),
        "config should be written inside the overridden data dir"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "data dir should be created with mode 0o700");
    }
}

#[test]
fn data_dir_override_wins_over_config_file_location() {
    let _guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("elsewhere").join("config.json");
    let data_dir = tmp.path().join("dd");

    let cfg = Config::load(Some(&config_path), Some(&data_dir)).unwrap();

    assert_eq!(cfg.data_dir, data_dir);
    assert!(data_dir.is_dir(), "overridden data dir should be created");
    assert!(
        config_path.is_file(),
        "config should still be written to the explicit --config path"
    );
}

#[test]
fn bare_config_filename_uses_current_dir() {
    let _cwd_guard = CWD_LOCK.lock().unwrap();
    let _env_guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let prev = std::env::current_dir().unwrap();
    std::env::set_current_dir(tmp.path()).unwrap();

    let loaded = Config::load(Some(Path::new("config.json")), None);
    std::env::set_current_dir(prev).unwrap();

    let cfg = loaded.unwrap();
    assert_eq!(cfg.data_dir, PathBuf::from("."));
    assert!(tmp.path().join("config.json").is_file());
}

#[test]
fn secrets_backend_defaults_auto() {
    let _guard = ENV_LOCK.lock().unwrap();
    // SAFETY: ENV_LOCK serializes every reader and writer of this var in
    // the test binary, so the removal cannot race another thread's read.
    unsafe {
        std::env::remove_var("REMOTEASE_SECRETS_BACKEND");
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");

    let cfg = Config::load(Some(&path), None).unwrap();

    assert_eq!(cfg.secrets_backend, None, "missing field should mean auto");
    // auto orders keychain first, file second — and degrades to file-only
    // when the build/platform has no keychain.
    assert_eq!(
        backend_names(cfg.secrets_backend.as_deref(), true).unwrap(),
        ["keychain", "file"]
    );
    assert_eq!(
        backend_names(cfg.secrets_backend.as_deref(), false).unwrap(),
        ["file"]
    );
}

#[test]
fn secrets_backend_file_skips_keychain() {
    let _guard = ENV_LOCK.lock().unwrap();
    // SAFETY: see secrets_backend_defaults_auto — ENV_LOCK serializes
    // every reader/writer of this var in the test binary.
    unsafe {
        std::env::remove_var("REMOTEASE_SECRETS_BACKEND");
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");
    std::fs::write(&path, r#"{"secrets": {"backend": "file"}}"#).unwrap();

    let cfg = Config::load(Some(&path), None).unwrap();

    assert_eq!(cfg.secrets_backend.as_deref(), Some("file"));
    // Even on a host where the keychain would be available, `file`
    // consults only the file backend — nothing registers a keychain read.
    assert_eq!(
        backend_names(cfg.secrets_backend.as_deref(), true).unwrap(),
        ["file"]
    );
}

#[test]
fn keychain_backend_unavailable_errors() {
    // `secrets.backend = "keychain"` is an explicit ask: with no OS
    // keychain the boot must error naming the backend, not silently fall
    // back to the file.
    let err = backend_names(Some("keychain"), false).unwrap_err();
    assert!(
        err.to_string().contains("keychain"),
        "error should name the keychain backend, got: {err}"
    );
}

#[test]
fn keychain_backend_reads_file_for_migration() {
    // An explicit `keychain` still lists the file last: a pre-keychain
    // install's secrets.key resolves and is promoted into the keychain
    // rather than a fresh key failing the next decrypt.
    assert_eq!(
        backend_names(Some("keychain"), true).unwrap(),
        ["keychain", "file"]
    );
}

#[test]
fn secrets_backend_unknown_value_errors() {
    let err = backend_names(Some("bogus"), true).unwrap_err();
    assert!(
        err.to_string().contains("bogus"),
        "error should echo the bad value, got: {err}"
    );
}

#[test]
fn secrets_backend_env_overrides_file() {
    let _guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");
    std::fs::write(&path, r#"{"secrets": {"backend": "keychain"}}"#).unwrap();
    // SAFETY: ENV_LOCK serializes every reader and writer of this var in
    // the test binary; it is removed again below before the guard drops.
    unsafe {
        std::env::set_var("REMOTEASE_SECRETS_BACKEND", "file");
    }

    let cfg = Config::load(Some(&path), None).unwrap();

    // SAFETY: same serialization as above — no other thread reads the var
    // while this test holds the lock.
    unsafe {
        std::env::remove_var("REMOTEASE_SECRETS_BACKEND");
    }
    assert_eq!(
        cfg.secrets_backend.as_deref(),
        Some("file"),
        "REMOTEASE_SECRETS_BACKEND should override the file value"
    );
}

#[test]
fn rotate_replaces_token_and_keeps_other_settings() {
    let _guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");
    std::fs::write(
        &path,
        r#"{"bind":"127.0.0.1:7999","session_token":"old-token-old-token-old-token-0000"}"#,
    )
    .unwrap();

    let new = Config::rotate_session_token(Some(&path), None).unwrap();

    assert_ne!(new, "old-token-old-token-old-token-0000");
    assert!(new.len() >= 32);
    let cfg = Config::load(Some(&path), None).unwrap();
    assert_eq!(cfg.session_token, new);
    assert_eq!(cfg.bind.port(), 7999);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

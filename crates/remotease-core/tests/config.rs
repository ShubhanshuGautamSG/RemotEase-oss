use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use remotease_core::config::Config;

// Guards tests that change the process working directory.
static CWD_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn load_missing_file_returns_defaults_and_generates_token() {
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
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");

    let first = Config::load(Some(&path), None).unwrap();
    assert!(path.exists(), "load should persist the generated config");

    let second = Config::load(Some(&path), None).unwrap();
    assert_eq!(first.session_token, second.session_token);
}

#[test]
fn data_dir_override_locates_config_in_data_dir() {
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
    let _guard = CWD_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let prev = std::env::current_dir().unwrap();
    std::env::set_current_dir(tmp.path()).unwrap();

    let loaded = Config::load(Some(Path::new("config.json")), None);
    std::env::set_current_dir(prev).unwrap();

    let cfg = loaded.unwrap();
    assert_eq!(cfg.data_dir, PathBuf::from("."));
    assert!(tmp.path().join("config.json").is_file());
}

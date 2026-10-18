//! The real `remotease` binary with no server running: the commands that
//! work on the data dir directly. Each test gets a throwaway data dir and
//! HOME, and a `bind` nothing listens on, so a developer's own `serve`
//! (default 127.0.0.1:7480) can never be reached by accident.
//!
//! Covered: output formats (human, `--json`, `-o yaml/plain`) are pure on
//! stdout, secrets never leak into any output, backup/restore through the
//! CLI, exit codes, and "never panics".

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

struct Env {
    root: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("home")).unwrap();
        let env = Self { root };
        std::fs::create_dir_all(env.data()).unwrap();
        // Port 1 is never a Remotease server: every command opens the
        // platform locally.
        std::fs::write(
            env.data().join("config.json"),
            r#"{"bind":"127.0.0.1:1","session_token":"fixed-test-token-0123456789abcdef0123456789abcdef"}"#,
        )
        .unwrap();
        env
    }

    fn data(&self) -> PathBuf {
        self.root.path().join("data")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.data(), args, None)
    }

    fn run_in(&self, data: &Path, args: &[&str], stdin: Option<&str>) -> Output {
        use std::io::Write;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_remotease"));
        cmd.arg("--data-dir")
            .arg(data)
            .args(args)
            .env("HOME", self.root.path().join("home"))
            .env("NO_COLOR", "1")
            .env("DBUS_SESSION_BUS_ADDRESS", "")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        if let Some(input) = stdin {
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
        }
        drop(child.stdin.take());
        child.wait_with_output().unwrap()
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn json(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not pure JSON ({e}):\n{}\nstderr:\n{}",
            out(o),
            err(o)
        )
    })
}

#[test]
fn version_prints_build_identity_in_every_format() {
    let e = Env::new();
    let human = e.run(&["version"]);
    assert!(human.status.success());
    let text = out(&human);
    assert!(regex_like(&text), "unexpected version line: {text:?}");

    let j = json(&e.run(&["version", "--json"]));
    assert_eq!(j["version"], env!("CARGO_PKG_VERSION"));
    assert!(j["commit"].as_str().is_some_and(|c| !c.is_empty()));
    assert!(j["built"].as_str().is_some_and(|d| d.len() == 10));

    let flag = e.run(&["--version"]);
    assert!(flag.status.success());
    assert!(out(&flag).contains(env!("CARGO_PKG_VERSION")));
}

/// `remotease 0.1.0 (abc1234, built 2026-10-18)` without a regex dependency.
fn regex_like(s: &str) -> bool {
    let s = s.trim();
    s.starts_with("remotease ") && s.contains(" (") && s.contains(", built ") && s.ends_with(')')
}

#[test]
fn config_path_and_show_never_print_the_session_token() {
    let e = Env::new();
    let token = "fixed-test-token-0123456789abcdef0123456789abcdef";

    let path = e.run(&["config", "path"]);
    assert!(path.status.success());
    assert_eq!(
        out(&path).trim(),
        e.data().join("config.json").to_string_lossy()
    );

    for args in [
        &["config", "show"][..],
        &["config", "show", "--json"],
        &["config", "show", "-o", "yaml"],
    ] {
        let o = e.run(args);
        assert!(o.status.success(), "{args:?}: {}", err(&o));
        assert!(!out(&o).contains(token), "{args:?} leaked the token");
        assert!(
            !err(&o).contains(token),
            "{args:?} leaked the token on stderr"
        );
    }
    let j = json(&e.run(&["config", "show", "--json"]));
    assert_eq!(j["bind"], "127.0.0.1:1");
}

#[test]
fn token_show_and_rotate_agree_with_the_config_file() {
    let e = Env::new();
    let first = out(&e.run(&["token", "show"])).trim().to_owned();
    assert_eq!(first, "fixed-test-token-0123456789abcdef0123456789abcdef");

    let rotated = e.run(&["token", "rotate"]);
    assert!(rotated.status.success(), "{}", err(&rotated));
    let after = out(&e.run(&["token", "show"])).trim().to_owned();
    assert_ne!(after, first, "rotation must change the token");
    assert!(after.len() >= 32, "token too short: {after:?}");
    assert!(
        after
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    );
    let cfg = std::fs::read_to_string(e.data().join("config.json")).unwrap();
    assert!(cfg.contains(&after));
    assert!(
        !cfg.contains(&first),
        "the old token must not linger in config.json"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(e.data().join("config.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "config.json holds the token");
    }
}

#[test]
fn secrets_are_listed_by_ref_and_never_by_material() {
    let e = Env::new();
    let made = e.run(&["secrets", "new-key", "e2e-key"]);
    assert!(made.status.success(), "{}", err(&made));
    let text = out(&made);
    assert!(
        text.contains("ssh-ed25519 "),
        "public half is printed: {text}"
    );
    assert!(
        !text.contains("PRIVATE KEY"),
        "private half must never print"
    );

    let put = e.run_in(
        &e.data(),
        &["secrets", "put", "password", "--stdin"],
        Some("hunter2-correct-horse\n"),
    );
    assert!(put.status.success(), "{}", err(&put));
    assert!(!out(&put).contains("hunter2"), "put echoed the secret");
    assert!(!err(&put).contains("hunter2"));

    for args in [
        &["secrets", "list"][..],
        &["secrets", "list", "--json"],
        &["secrets", "list", "-o", "yaml"],
        &["secrets", "list", "-o", "plain"],
    ] {
        let o = e.run(args);
        assert!(o.status.success(), "{args:?}: {}", err(&o));
        let all = format!("{}{}", out(&o), err(&o));
        assert!(!all.contains("hunter2"), "{args:?} leaked a password");
        assert!(!all.contains("PRIVATE KEY"), "{args:?} leaked a key");
        assert!(
            all.contains("ssh_key:") && all.contains("password:"),
            "{args:?} lists both refs: {all}"
        );
    }
    // Regression: a list under a key named "secrets" was blanked to "•••".
    let j = json(&e.run(&["secrets", "list", "--json"]));
    let rows = j["secrets"]
        .as_array()
        .expect("secrets is a list, not redacted");
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r["ref"].as_str().is_some() && r["kind"].as_str().is_some())
    );

    // The sealed file is not plaintext.
    let sealed = std::fs::read(e.data().join("secrets/secrets.age")).unwrap();
    assert!(!String::from_utf8_lossy(&sealed).contains("hunter2"));
}

#[test]
fn secrets_put_refuses_an_empty_value_and_a_bad_kind() {
    let e = Env::new();
    let empty = e.run_in(
        &e.data(),
        &["secrets", "put", "password", "--stdin"],
        Some("\n"),
    );
    assert!(!empty.status.success(), "an empty secret must be refused");
    let bad = e.run_in(
        &e.data(),
        &["secrets", "put", "banana", "--stdin"],
        Some("x\n"),
    );
    assert!(!bad.status.success());
    assert!(!out(&bad).contains('x') || out(&bad).is_empty());
    assert!(!err(&bad).contains("panicked"));
}

#[test]
fn backup_and_restore_through_the_cli() {
    let e = Env::new();
    e.run(&["secrets", "new-key", "k"]);
    let archive = e.root.path().join("b.tar.gz");
    let archive_s = archive.to_str().unwrap();

    let b = e.run(&["backup", archive_s]);
    assert!(b.status.success(), "{}", err(&b));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&archive).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    // Never overwrites.
    let again = e.run(&["backup", archive_s]);
    assert!(!again.status.success());
    assert!(archive.exists());

    // --no-key says so and omits the key.
    let nokey = e.root.path().join("nokey.tar.gz");
    let n = e.run(&["backup", nokey.to_str().unwrap(), "--no-key"]);
    assert!(n.status.success());
    assert!(out(&n).contains("NOT included"), "{}", out(&n));

    // Restore into an empty data dir; token and config are not part of it.
    let fresh = e.root.path().join("fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    let r = e.run_in(&fresh, &["restore", archive_s], None);
    assert!(r.status.success(), "{}", err(&r));
    assert!(fresh.join("remotease.db").is_file());
    assert!(fresh.join("secrets/secrets.age").is_file());
    let listed = e.run_in(&fresh, &["secrets", "list", "--json"], None);
    assert_eq!(
        json(&listed)["secrets"].as_array().unwrap().len(),
        1,
        "the sealed key came back"
    );

    // An existing install is refused without --force, kept with it.
    let refused = e.run_in(&fresh, &["restore", archive_s], None);
    assert!(!refused.status.success());
    assert!(err(&refused).contains("--force"), "{}", err(&refused));
    let forced = e.run_in(&fresh, &["restore", archive_s, "--force"], None);
    assert!(forced.status.success(), "{}", err(&forced));
    assert!(fresh.join("remotease.pre-restore").is_file());
}

#[test]
fn restore_rejects_junk_and_leaves_the_install_alone() {
    let e = Env::new();
    e.run(&["secrets", "new-key", "keep-me"]);
    let before = std::fs::read(e.data().join("remotease.db")).unwrap();
    for (name, bytes) in [
        ("empty.tar.gz", Vec::new()),
        ("text.tar.gz", b"not an archive".to_vec()),
        (
            "noise.tar.gz",
            (0..2048u32).map(|i| (i * 7 % 251) as u8).collect(),
        ),
    ] {
        let p = e.root.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        let o = e.run(&["restore", p.to_str().unwrap(), "--force"]);
        assert!(!o.status.success(), "{name}: should fail");
        assert!(!err(&o).contains("panicked"), "{name}: panicked");
    }
    assert_eq!(
        std::fs::read(e.data().join("remotease.db")).unwrap(),
        before
    );
    assert!(!e.data().join("remotease.pre-restore").exists());
    let still = e.run(&["secrets", "list", "--json"]);
    assert_eq!(json(&still)["secrets"].as_array().unwrap().len(), 1);
}

#[test]
fn machine_formats_keep_stdout_pure() {
    let e = Env::new();
    // The "no serve … opening the platform locally" notice is stderr chatter.
    for args in [
        &["hosts", "list"][..],
        &["jobs", "list"],
        &["backlog", "list"],
        &["providers", "list"],
        &["vm", "list"],
        &["plugins", "list"],
        &["secrets", "list"],
        &["status"],
        &["version"],
        &["config", "show"],
    ] {
        let mut a: Vec<&str> = args.to_vec();
        a.push("--json");
        let o = e.run(&a);
        assert!(o.status.success(), "{a:?}: {}", err(&o));
        let _ = json(&o); // panics with both streams if stdout is not pure JSON
        let mut y = args.to_vec();
        y.extend(["-o", "yaml"]);
        let o = e.run(&y);
        assert!(o.status.success(), "{y:?}: {}", err(&o));
        assert!(
            !out(&o).contains("no serve on"),
            "{y:?}: notice leaked to stdout"
        );
    }
}

#[test]
fn usage_errors_exit_2_and_help_exits_0_without_panics() {
    let e = Env::new();
    for args in [
        &["nonsense"][..],
        &["--no-such-flag"],
        &["jobs", "show"],
        &["jobs", "show", "not-a-number"],
        &["secrets", "put"],
        &["backup"],
        &["restore"],
    ] {
        let o = e.run(args);
        assert_eq!(
            o.status.code(),
            Some(2),
            "{args:?} should be a usage error: {}",
            err(&o)
        );
        assert!(!err(&o).contains("panicked"), "{args:?}");
        assert!(
            err(&o).contains("Usage") || err(&o).contains("--help"),
            "{args:?} should point at usage: {}",
            err(&o)
        );
    }
    // A missing value is prompted for on a terminal; with no terminal it must
    // fail fast and say why, not hang or panic.
    let o = e.run(&["hosts", "import"]);
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(err(&o).contains("interactive input needed"), "{}", err(&o));
    assert!(!err(&o).contains("panicked"));
    for args in [
        &["--help"][..],
        &["hosts", "--help"],
        &["jobs", "--help"],
        &["secrets", "--help"],
        &["providers", "--help"],
        &["market", "--help"],
        &["dev", "--help"],
        &["fleet", "--help"],
        &["plugins", "--help"],
        &["vm", "--help"],
        &["backlog", "--help"],
        &["shell", "--help"],
        &["config", "--help"],
        &["token", "--help"],
        &["backup", "--help"],
        &["restore", "--help"],
    ] {
        let o = e.run(args);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", err(&o));
        assert!(out(&o).contains("Usage"), "{args:?}");
    }
}

#[test]
fn completions_exist_for_every_shell() {
    let e = Env::new();
    for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
        let o = e.run(&["completions", shell]);
        assert!(o.status.success(), "{shell}: {}", err(&o));
        assert!(out(&o).contains("remotease"), "{shell}");
    }
    let bad = e.run(&["completions", "tcsh"]);
    assert_eq!(bad.status.code(), Some(2));
}

#[test]
fn a_closed_stdout_does_not_panic() {
    // `remotease completions bash | head -1`: the reader goes away early.
    let e = Env::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_remotease"))
        .arg("--data-dir")
        .arg(e.data())
        .args(["completions", "bash"])
        .env("HOME", e.root.path().join("home"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    {
        use std::io::Read;
        let mut first = [0u8; 16];
        let mut s = stdout;
        s.read_exact(&mut first).unwrap();
        // dropped here: the pipe closes with the rest unread
    }
    let o = child.wait_with_output().unwrap();
    assert!(
        !String::from_utf8_lossy(&o.stderr).contains("panicked"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
}

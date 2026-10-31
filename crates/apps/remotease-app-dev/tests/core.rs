//! M4 Task 3 acceptance: the dev app's pure core — release/arch
//! resolution, generated install/uninstall/verify text, status parsing,
//! input validation, and the wire schemas both shells share.

use remotease_app_dev::core::{
    self, CODE_SERVER_VERSION, CoreError, DevStatus, REMOTE_PORT, ReleaseSpec, UNINSTALL_STEP,
    schema,
};
use serde_json::{Value, json};

fn invalid(err: &CoreError) -> &str {
    match err {
        CoreError::InvalidInput(m) => m,
        other => panic!("expected InvalidInput, got {other:?}"),
    }
}

// ── constants ───────────────────────────────────────────────────────

#[test]
fn constants_pinned() {
    // A dotted semver — the pinned release (>=7 days old at pin time).
    assert!(CODE_SERVER_VERSION.split('.').count() == 3);
    assert!(
        CODE_SERVER_VERSION
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.')
    );
    assert_eq!(REMOTE_PORT, 8080);
    assert_eq!(UNINSTALL_STEP, "uninstall");
}

// ── detect_arch ─────────────────────────────────────────────────────

#[test]
fn detect_arch_maps() {
    assert_eq!(core::detect_arch("x86_64").unwrap(), "amd64");
    assert_eq!(core::detect_arch("aarch64").unwrap(), "arm64");
    // uname -m sometimes arrives with surrounding whitespace.
    assert_eq!(core::detect_arch("  aarch64\n").unwrap(), "arm64");
}

#[test]
fn detect_arch_rejects_unknown() {
    for bad in [
        "armv7l",
        "riscv64",
        "i686",
        "ppc64le",
        "",
        "x86_64; rm -rf /",
    ] {
        match core::detect_arch(bad) {
            Err(CoreError::InvalidInput(_)) => {}
            other => panic!("detect_arch({bad:?}) should reject, got {other:?}"),
        }
    }
}

// ── release_url ─────────────────────────────────────────────────────

#[test]
fn release_url_builds_github_url() {
    let spec = ReleaseSpec {
        version: "4.138.0".to_string(),
        arch: "amd64".to_string(),
    };
    assert_eq!(
        core::release_url(&spec),
        "https://github.com/coder/code-server/releases/download/v4.138.0/code-server-4.138.0-linux-amd64.tar.gz"
    );
    let spec = ReleaseSpec {
        version: "4.138.0".to_string(),
        arch: "arm64".to_string(),
    };
    assert!(core::release_url(&spec).ends_with("-linux-arm64.tar.gz"));
}

// ── release_version ─────────────────────────────────────────────────

#[test]
fn release_version_extracts_release_semver() {
    assert_eq!(
        core::release_version(
            "https://github.com/coder/code-server/releases/download/v9.9.9/code-server-9.9.9-linux-amd64.tar.gz"
        ),
        "9.9.9"
    );
    assert_eq!(
        core::release_version("https://mirror.test/cs/code-server-1.2.3-linux-arm64.tar.gz"),
        "1.2.3"
    );
}

#[test]
fn release_version_falls_back_to_tarball_name() {
    // An override may not be a versioned release at all — the row then
    // records the tarball's own name, never the pinned default.
    assert_eq!(
        core::release_version("https://example.test/fixtures/fake-code-server.tar.gz"),
        "fake-code-server.tar.gz"
    );
    assert_eq!(
        core::release_version("https://example.test/cs/nightly.tar.gz"),
        "nightly.tar.gz"
    );
}

// ── unit_file ───────────────────────────────────────────────────────

#[test]
fn unit_file_golden() {
    let unit = core::unit_file("deploy", 8080);
    let expected = "\
[Unit]
Description=Remotease code-server (dev app; reinstall via dev.setup)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=deploy
ExecStart=$HOME/.local/bin/code-server --bind-addr 127.0.0.1:8080 --auth none
Restart=on-failure
RestartSec=3

[Install]
WantedBy=multi-user.target
";
    assert_eq!(unit, expected);
}

#[test]
fn unit_file_port_threaded() {
    assert!(core::unit_file("root", 9090).contains("127.0.0.1:9090"));
}

// ── install_script ──────────────────────────────────────────────────

#[test]
fn install_script_shape() {
    let url = "https://github.com/coder/code-server/releases/download/v4.138.0/code-server-4.138.0-linux-amd64.tar.gz";
    let s = core::install_script(url, 8080).unwrap();

    assert!(s.starts_with("set -euo pipefail"), "script must fail fast");
    // Layout dirs under ~/.local — never touches system paths except
    // the systemd unit file, which goes through $SUDO tee.
    assert!(s.contains("$HOME/.local/lib"));
    assert!(s.contains("$HOME/.local/bin"));
    assert!(s.contains("$HOME/.local/share/remotease-dev"));
    // Download runs on the box: curl primary, wget fallback.
    assert!(s.contains("curl -fsSL"));
    assert!(s.contains("wget"));
    // The release URL lands quoted, never concatenated into a command.
    assert!(s.contains(&format!("'{url}'")));
    // Extract + link.
    assert!(s.contains("tar -xzf"));
    assert!(s.contains("ln -sfn"));
    // Privilege ladder: root → no sudo; non-root → sudo -n probe.
    assert!(s.contains("id -u"));
    assert!(s.contains("sudo -n"));
    // systemd path: tee the unit under /etc/systemd/system, reload,
    // enable, restart — a plain enable/start would leave a stale
    // release running on reinstall.
    assert!(s.contains("/etc/systemd/system/"));
    assert!(s.contains("remotease-code-server.service"));
    assert!(s.contains("tee \"$UNIT_PATH\""));
    assert!(s.contains("daemon-reload"));
    assert!(s.contains("systemctl enable \"$UNIT\""));
    assert!(s.contains("systemctl restart \"$UNIT\""));
    // nohup fallback for boxes without systemd or without sudo.
    assert!(s.contains("nohup"));
    assert!(s.contains("pid") || s.contains("PID_FILE"));
    // code-server binds loopback only with no auth — reachable only
    // through the SSH local forward, never a public listener.
    assert!(s.contains("--bind-addr 127.0.0.1:8080 --auth none"));
}

#[test]
fn install_script_embeds_unit_for_runtime_user() {
    let s = core::install_script("https://example.com/cs.tar.gz", 8080).unwrap();
    // The remote script resolves the ssh user itself — the generated
    // unit text lands with the $DEV_USER token expanded remotely.
    assert!(s.contains("DEV_USER=\"$(id -un)\""));
    assert!(s.contains("User=$DEV_USER"));
}

#[test]
fn install_script_rejects_unsafe_url_itself() {
    // pub API — it cannot trust that a caller ran setup_input first, so
    // anything that would break the single-quoted embedding (or pull a
    // non-tarball) is rejected here, not only in input parsing.
    for bad in [
        "https://example.com/x.tar.gz'; rm -rf /; '",
        "http://example.com/x.tar.gz",
        "ftp://example.com/x.tar.gz",
        "https://example.com/x.zip",
        "https://example.com/x .tar.gz",
        "https://example.com/x\n.tar.gz",
    ] {
        match core::install_script(bad, 8080) {
            Err(CoreError::InvalidInput(_)) => {}
            other => panic!("install_script({bad:?}) should reject, got {other:?}"),
        }
    }
}

#[test]
fn install_script_wget_retries_failed_curl() {
    // wget is not only an availability fallback — a failed curl
    // download must retry through wget before giving up.
    let s = core::install_script("https://example.com/cs.tar.gz", 8080).unwrap();
    let curl = s.find("curl -fsSL \"$RELEASE_URL\"").expect("curl attempt");
    let wget_retry = s.find("elif command -v wget").expect("wget retry path");
    assert!(curl < wget_retry, "wget must be tried after curl fails");
    assert!(s.contains("download failed"));
}

#[test]
fn install_script_validates_top_before_rm() {
    // TOP comes from `tar -tzf` output — '.', '..', option-looking or
    // whitespace names must be rejected before they reach `rm -rf`.
    let s = core::install_script("https://example.com/cs.tar.gz", 8080).unwrap();
    let guard = s.find("case \"$TOP\" in").expect("TOP validation");
    let rm = s.find("rm -rf -- \"$LIB_DIR/$TOP\"").expect("rm call");
    assert!(guard < rm, "TOP must be validated before rm -rf uses it");
    assert!(s.contains(".."));
}

#[test]
fn install_script_checks_binary_after_extract() {
    // A tarball that isn't code-server (e.g. via release_url override)
    // must fail instead of leaving a dangling symlink behind.
    let s = core::install_script("https://example.com/cs.tar.gz", 8080).unwrap();
    let check = s
        .find("$LIB_DIR/$TOP/bin/code-server\" ]")
        .expect("binary existence check");
    let link = s.find("ln -sfn").unwrap();
    assert!(check < link, "binary must be checked before symlinking");
}

// ── generated text executed under a real shell ──────────────────────

fn have(cmd: &str) -> bool {
    std::process::Command::new("sh")
        .args(["-c", &format!("command -v {cmd} >/dev/null 2>&1")])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// Replays a bash pipeline against a real tarball — meaningful only
// under a unix bash/tar; Git Bash on Windows can't resolve the
// host-style paths and its tar isn't the gnu tar the script deploys to.
#[cfg(unix)]
#[test]
fn install_script_top_extraction_survives_pipefail() {
    // `tar -tzf | head -n1` dies under `set -euo pipefail`: head exits
    // after one line, tar takes SIGPIPE, and the pipeline reports 141 —
    // `set -e` then kills the script before extraction even starts. The
    // TOP pipeline must consume tar's whole stream. Replays the
    // generated `TOP=...` line verbatim in bash against a tarball big
    // enough to overflow a 64KiB pipe buffer (a real code-server
    // tarball has thousands of entries).
    for cmd in ["bash", "tar"] {
        if !have(cmd) {
            eprintln!("skipping: {cmd} not on PATH");
            return;
        }
    }

    let s = core::install_script("https://example.com/cs.tar.gz", 8080).unwrap();
    let top_line = s
        .lines()
        .find(|l| l.trim_start().starts_with("TOP=\""))
        .expect("TOP extraction line");

    let tmp = tempfile::tempdir().unwrap();
    let top = "code-server-9.9.9-linux-amd64";
    let topdir = tmp.path().join(top);
    std::fs::create_dir_all(&topdir).unwrap();
    for i in 0..3000 {
        std::fs::write(topdir.join(format!("f{i}")), b"x").unwrap();
    }
    let tarball = tmp.path().join("cs.tar.gz");
    let st = std::process::Command::new("tar")
        .arg("-czf")
        .arg(&tarball)
        .arg("-C")
        .arg(tmp.path())
        .arg(top)
        .status()
        .unwrap();
    assert!(st.success(), "fixture tarball build failed");

    let probe = tmp.path().join("probe.sh");
    std::fs::write(
        &probe,
        format!(
            "set -euo pipefail\nTARBALL='{}'\n{top_line}\nprintf '%s\\n' \"$TOP\"\n",
            tarball.display()
        ),
    )
    .unwrap();
    let out = std::process::Command::new("bash")
        .arg(&probe)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "TOP pipeline died under pipefail: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), top);
}

#[test]
#[cfg(target_os = "linux")]
fn verify_cmd_pattern_matches_only_our_port() {
    // `[c]ode-server.*8080` also matches a code-server bound to :18080
    // or :80801 — the port must be anchored so dev.status/dev.uninstall
    // can't see or kill another port's process. Spawns sleep processes
    // whose argv is faked via `exec -a` and matches them with the
    // pattern verbatim from verify_cmd.
    for cmd in ["bash", "pgrep", "sleep"] {
        if !have(cmd) {
            eprintln!("skipping: {cmd} not on PATH");
            return;
        }
    }

    let probe = core::verify_cmd(8080);
    let pat = probe
        .split("pgrep -f '")
        .nth(1)
        .and_then(|r| r.split('\'').next())
        .expect("pgrep pattern in verify_cmd");

    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("fake.sh");
    // Written to a file (not `bash -c`) so the wrapper's own cmdline
    // can't itself match the pattern under test.
    std::fs::write(
        &script,
        format!(
            concat!(
                "bash -c 'exec -a \"code-server --bind-addr 127.0.0.1:18080 --auth none\" sleep 30' &\n",
                "D1=$!\n",
                "bash -c 'exec -a \"code-server --bind-addr 127.0.0.1:80801 --auth none\" sleep 30' &\n",
                "D2=$!\n",
                "bash -c 'exec -a \"code-server --bind-addr 127.0.0.1:8080 --auth none\" sleep 30' &\n",
                "R1=$!\n",
                "sleep 0.5\n",
                "pgrep -f '{pat}' | sort -n > '{got}'\n",
                "kill \"$D1\" \"$D2\" \"$R1\" 2>/dev/null\n",
                "echo \"D1=$D1 D2=$D2 R1=$R1\"\n",
            ),
            pat = pat,
            got = tmp.path().join("got").display()
        ),
    )
    .unwrap();
    let out = std::process::Command::new("bash")
        .arg(&script)
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stdout);
    let pid = |name: &str| -> i64 {
        log.split_whitespace()
            .find_map(|w| w.strip_prefix(name))
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("{name} pid not reported: {log}"))
    };
    let (d1, d2, r1) = (pid("D1="), pid("D2="), pid("R1="));
    let got = std::fs::read_to_string(tmp.path().join("got")).unwrap();
    let pids: Vec<i64> = got
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect();
    assert!(pids.contains(&r1), "our :8080 process missed: got={got}");
    assert!(!pids.contains(&d1), ":18080 decoy matched: got={got}");
    assert!(!pids.contains(&d2), ":80801 decoy matched: got={got}");
}

// ── uninstall_script ────────────────────────────────────────────────

#[test]
fn uninstall_script_pkill_self_excluding() {
    // Same hazard as verify_cmd: if the script ever travels via a
    // remote `sh -c` wrapper, an unbracketed pattern would match the
    // wrapper's own argv and pkill would kill it mid-run.
    let s = core::uninstall_script(8080);
    // Anchored to this app's own install dir — a foreign code-server on
    // the same port must not match.
    assert!(s.contains("pkill -f '[.]local/lib/code-server.*:8080([^0-9]|$)'"));
    assert!(!s.contains("pkill -f '.local/lib/code-server"));
    assert!(!s.contains("pkill -f 'code-server"));
}

#[test]
fn uninstall_script_best_effort() {
    let s = core::uninstall_script(8080);

    // Must never abort mid-way: no `set -e`, exits 0 on a clean pass.
    assert!(!s.contains("set -e"));
    assert!(s.contains("exit 0"));
    // Unit stopped/disabled only if present; pidfile kill guarded.
    assert!(s.contains("systemctl stop"));
    assert!(s.contains("systemctl disable"));
    assert!(s.contains("PID_FILE"));
    // Removes install dir glob, symlink, unit file, run dir.
    assert!(s.contains("code-server-*"));
    assert!(s.contains("\"$BIN_DIR/code-server\""));
    assert!(s.contains("/etc/systemd/system/"));
    assert!(s.contains("remotease-code-server.service"));
    assert!(s.contains("remotease-dev"));
    // Reports what it removed.
    assert!(s.contains("removed"));
}

#[test]
fn uninstall_script_fails_when_managed_state_survives() {
    // A removal that fails must not exit 0 — the job would delete the
    // install row while state still exists on the box.
    let s = core::uninstall_script(8080);
    assert!(s.contains("FAILED=0"));
    assert!(s.contains("INCOMPLETE"));
    assert!(
        s.contains("systemctl stop \"$UNIT\" 2>/dev/null && note \"service stopped\" || FAILED=1")
    );
    assert!(s.contains("rm -rf \"$RUN_DIR\" && note \"run dir\" || FAILED=1"));
    // The recorded-pid kill verifies identity first: a recycled pid
    // must never be signalled.
    assert!(s.contains("ps -p \"$PID\" -o args="));
    assert!(s.contains("*code-server*.local*|*.local*code-server*)"));
}

#[test]
fn install_script_restarts_and_verifies_running_release() {
    // `enable --now` is a no-op restart on an already-active unit — a
    // reinstall must `restart`, and the script must prove the process
    // serving the port came from the release just extracted.
    let url = core::release_url(&core::ReleaseSpec {
        version: core::CODE_SERVER_VERSION.to_string(),
        arch: "amd64".to_string(),
    });
    let s = core::install_script(&url, 8080).unwrap();
    assert!(s.contains("systemctl enable \"$UNIT\""));
    assert!(s.contains("systemctl restart \"$UNIT\""));
    assert!(!s.contains("enable --now"));
    assert!(s.contains("RUNNING_NEW"));
    assert!(s.contains("readlink -f \"/proc/$p/exe\""));
    assert!(s.contains("\"$LIB_DIR/$TOP\"*)"));
}

// ── verify_cmd / status_parse ───────────────────────────────────────

#[test]
fn verify_cmd_shape() {
    let s = core::verify_cmd(8080);
    // The probe runs through a remote `sh -c` wrapper whose argv
    // contains the pattern — an unbracketed `code-server.*` would
    // self-match the wrapper and pgrep would always report a pid.
    // `[c]ode-server` matches the real process, never the wrapper text.
    assert!(s.contains("pgrep -f '[c]ode-server.*:8080([^0-9]|$)'"));
    assert!(!s.contains("'code-server"));
    assert!(s.contains("curl -sf"));
    assert!(s.contains("127.0.0.1:8080/healthz"));
}

#[test]
fn status_parse_truth_table() {
    let pids = "421\n";
    assert_eq!(
        core::status_parse(pids, true),
        DevStatus {
            running: true,
            listening: true
        }
    );
    assert_eq!(
        core::status_parse(pids, false),
        DevStatus {
            running: true,
            listening: false
        }
    );
    assert_eq!(
        core::status_parse("", true),
        DevStatus {
            running: false,
            listening: true
        }
    );
    assert_eq!(
        core::status_parse("  \n", false),
        DevStatus {
            running: false,
            listening: false
        }
    );
}

// ── input parsing ───────────────────────────────────────────────────

#[test]
fn setup_input_minimal() {
    let inp = core::setup_input(&json!({"vps_id": 3})).unwrap();
    assert_eq!(inp.vps_id, 3);
    assert_eq!(inp.workspace, None);
    assert_eq!(inp.release_url, None);
}

#[test]
fn setup_input_workspace_charset() {
    // Safe relative and absolute paths pass.
    for ok in ["proj", "a/b/c", "/home/deploy/x", "~/code", "a.b_c-d"] {
        let inp = core::setup_input(&json!({"vps_id": 1, "workspace": ok})).unwrap();
        assert_eq!(inp.workspace.as_deref(), Some(ok));
    }
    // Anything that could break out of a quoted arg or wander is out.
    for bad in [
        "a;b", "a b", "a$(id)", "a`id`", "a|b", "a&b", "a'b", "a\"b", "../etc", "a/../b", "a*b",
        "a\nb", "",
    ] {
        let err = core::setup_input(&json!({"vps_id": 1, "workspace": bad})).unwrap_err();
        invalid(&err);
    }
}

#[test]
fn setup_input_release_url_override() {
    let inp = core::setup_input(&json!({
        "vps_id": 1,
        "release_url": "https://example.test/fixtures/fake-code-server.tar.gz"
    }))
    .unwrap();
    assert_eq!(
        inp.release_url.as_deref(),
        Some("https://example.test/fixtures/fake-code-server.tar.gz")
    );

    // file:// is the staged-tarball escape hatch — gated behind
    // REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL=1 so it is not part of the
    // always-on API surface. Ungated it rejects like any other scheme.
    // SAFETY: the only test in this binary touching the var, run
    // serially against the two setup_input calls below.
    unsafe {
        std::env::remove_var("REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL");
    }
    let err = core::setup_input(&json!({
        "vps_id": 1,
        "release_url": "file:///root/fixtures/fake-code-server.tar.gz"
    }))
    .unwrap_err();
    invalid(&err);

    unsafe {
        std::env::set_var("REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL", "1");
    }
    let inp = core::setup_input(&json!({
        "vps_id": 1,
        "release_url": "file:///root/fixtures/fake-code-server.tar.gz"
    }))
    .unwrap();
    assert_eq!(
        inp.release_url.as_deref(),
        Some("file:///root/fixtures/fake-code-server.tar.gz")
    );
    unsafe {
        std::env::remove_var("REMOTEASE_DEV_ALLOW_FILE_RELEASE_URL");
    }

    // https/file + .tar.gz only — http, non-tarball, and shell-breaking
    // URLs are all rejected.
    for bad in [
        "http://example.com/x.tar.gz",
        "https://example.com/x.zip",
        "ftp://example.com/x.tar.gz",
        "https://example.com/x.tar.gz'; rm -rf /",
        "https://example.com/x .tar.gz",
        "",
    ] {
        let err = core::setup_input(&json!({"vps_id": 1, "release_url": bad})).unwrap_err();
        invalid(&err);
    }
}

#[test]
fn setup_input_vps_id_required() {
    assert!(core::setup_input(&json!({})).is_err());
    assert!(core::setup_input(&json!({"vps_id": "3"})).is_err());
}

#[test]
fn open_input_shape() {
    let inp = core::open_input(&json!({"vps_id": 7, "workspace": "x"})).unwrap();
    assert_eq!(inp.vps_id, 7);
    assert_eq!(inp.workspace.as_deref(), Some("x"));
    assert!(core::open_input(&json!({"workspace": "x"})).is_err());
    assert!(core::open_input(&json!({"vps_id": 1, "workspace": "a;b"})).is_err());
}

#[test]
fn uninstall_input_shape() {
    assert_eq!(
        core::uninstall_input(&json!({"vps_id": 2})).unwrap().vps_id,
        2
    );
    assert!(core::uninstall_input(&json!({})).is_err());
}

#[test]
fn row_workspace_revalidates_stored_text() {
    // `inventory.dev.set` stores whatever a caller sends — the row is
    // not proof of validation. The read helper applies the same rules
    // `open_input` does: valid values pass through, anything unsafe
    // comes back absent rather than reaching a URL verbatim.
    for ok in ["proj", "/srv/app", "~/code", "a.b_c-d"] {
        let install = json!({ "workspace": ok });
        assert_eq!(core::row_workspace(&install).as_deref(), Some(ok));
    }
    for bad in ["/bad path?x=1#f", "/a/../b", "w;rm -rf /", "x y", "a'b", ""] {
        let install = json!({ "workspace": bad });
        assert_eq!(
            core::row_workspace(&install),
            None,
            "stored workspace {bad:?} must be dropped"
        );
    }
    // Absent or non-string workspace reads as absent, never an error.
    assert_eq!(core::row_workspace(&json!({})), None);
    assert_eq!(core::row_workspace(&json!({ "workspace": null })), None);
    assert_eq!(core::row_workspace(&json!({ "workspace": 5 })), None);
}

// ── schemas ─────────────────────────────────────────────────────────

#[test]
fn schemas_wire_shape() {
    let cases: Vec<(&str, (Value, Value))> = vec![
        ("setup", schema::setup()),
        ("status", schema::status()),
        ("open", schema::open()),
        ("close", schema::close()),
        ("remote_ssh", schema::remote_ssh()),
        ("uninstall", schema::uninstall()),
    ];
    for (name, (inp, out)) in &cases {
        assert_eq!(inp["type"], "object", "{name} input type");
        assert_eq!(inp["additionalProperties"], false, "{name} input closed");
        assert_eq!(out["type"], "object", "{name} output type");
    }

    // vps_id required everywhere.
    for (name, (inp, _)) in &cases {
        let req = inp["required"].as_array().unwrap();
        assert!(req.iter().any(|v| v == "vps_id"), "{name} requires vps_id");
    }

    let (setup_in, setup_out) = schema::setup();
    assert!(setup_in["properties"]["workspace"].is_object());
    assert!(setup_in["properties"]["release_url"].is_object());
    assert!(
        setup_out["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "job_id")
    );

    let (_, status_out) = schema::status();
    for f in ["install", "running", "listening", "forward"] {
        assert!(
            status_out["properties"][f].is_object()
                || status_out["properties"][f].is_boolean()
                || status_out["properties"][f].is_array(),
            "status out {f}"
        );
    }

    let (_, open_out) = schema::open();
    assert!(open_out["properties"]["url"].is_object());
    assert!(open_out["properties"]["local_port"].is_object());

    let (uninstall_in, _) = schema::uninstall();
    // The destructive gate is discoverable from the schema itself.
    let desc = uninstall_in["description"].as_str().unwrap_or("");
    assert!(
        desc.contains("destruct") || desc.contains("approval"),
        "uninstall schema documents the gate"
    );
}

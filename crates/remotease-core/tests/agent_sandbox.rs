//! The agent filesystem sandbox, enforced by the real kernel: an "agent"
//! launched through `remotease sandbox-exec` with the operator policy must
//! not read Remotease's data dir or SSH keys, even from a child process,
//! while its own login files, its workspace and system tools keep working.
//! Skips where Landlock is unavailable (non-Linux, old kernels).

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;

use remotease_shell::sandbox::{self, Policy};

fn write(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

/// Run `sh -c script` as the sandboxed agent; returns stdout.
fn run_agent(policy: &Policy, script: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_remotease"))
        .arg("sandbox-exec")
        .args(policy.to_args())
        .arg("--")
        .args(["/bin/sh", "-c", script])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "launcher failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn sandboxed_agent_cannot_read_remotease_data_or_ssh_keys() {
    if !sandbox::supported() {
        eprintln!("Landlock unavailable here; skipping");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let data = h.join(".remotease");
    let ws = data.join("operator/01TEST");
    write(
        &data.join("config.json"),
        "{\"session_token\":\"SECRET-TOKEN\"}",
    );
    write(&data.join("secrets.key"), "MASTER-KEY");
    write(&h.join(".ssh/id_ed25519"), "PRIVATE-KEY");
    write(&h.join(".local/share/keyrings/login.keyring"), "KEYRING");
    write(&h.join(".claude/.credentials.json"), "agent-login-ok");
    write(&ws.join("remotease-brief.md"), "brief-ok");
    let policy = Policy::for_agent(h, &data, &ws, &data.join("runtime"));

    let check = |path: &Path| format!("cat '{}' 2>/dev/null || echo DENIED", path.display());
    let script = [
        check(&data.join("config.json")),
        check(&data.join("secrets.key")),
        check(&h.join(".ssh/id_ed25519")),
        check(&h.join(".local/share/keyrings/login.keyring")),
        // A child of a child: inheritance is the whole point.
        format!(
            "sh -c \"cat '{}' 2>/dev/null || echo DENIED\"",
            data.join("config.json").display()
        ),
        check(&h.join(".claude/.credentials.json")),
        check(&ws.join("remotease-brief.md")),
        format!(
            "echo note > '{}' && echo WROTE",
            ws.join("scratch.txt").display()
        ),
        format!(
            "echo x > '{}' 2>/dev/null && echo LEAKED || echo DENIED",
            data.join("planted.txt").display()
        ),
        "uname -s".to_string(),
    ]
    .join("; echo; ");
    let out = run_agent(&policy, &script);
    let lines: Vec<&str> = out.lines().filter(|l| !l.is_empty()).collect();

    assert_eq!(
        lines,
        [
            "DENIED", // data dir: session token
            "DENIED", // data dir: secrets master key
            "DENIED", // ~/.ssh
            "DENIED", // keyring
            "DENIED", // grandchild reading the token
            "agent-login-ok",
            "brief-ok",
            "WROTE",
            "DENIED", // cannot write into the data dir either
            "Linux",
        ],
        "full output: {out}"
    );
    assert!(
        !out.contains("SECRET-TOKEN")
            && !out.contains("PRIVATE-KEY")
            && !out.contains("MASTER-KEY")
    );
}

#[test]
fn launcher_refuses_to_run_without_a_command() {
    let out = Command::new(env!("CARGO_BIN_EXE_remotease"))
        .args(["sandbox-exec", "--ro", "/usr"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn sandboxed_agent_is_not_handed_bus_or_agent_sockets() {
    if !sandbox::supported() {
        eprintln!("Landlock unavailable here; skipping");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join(".remotease");
    let ws = data.join("operator/01TEST");
    write(&ws.join("x"), "x");
    let policy = Policy::for_agent(home.path(), &data, &ws, &data.join("runtime"));
    let out = Command::new(env!("CARGO_BIN_EXE_remotease"))
        .arg("sandbox-exec")
        .args(policy.to_args())
        .arg("--")
        .args(["/bin/sh", "-c", "env"])
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1/bus")
        .env("SSH_AUTH_SOCK", "/tmp/agent.sock")
        .env("GNOME_KEYRING_CONTROL", "/run/user/1/keyring")
        .env("KEEP_ME", "yes")
        .output()
        .unwrap();
    assert!(out.status.success());
    let env = String::from_utf8_lossy(&out.stdout);
    for var in sandbox::AMBIENT_AUTHORITY_ENV {
        assert!(
            !env.contains(&format!("{var}=")),
            "{var} leaked into the agent"
        );
    }
    assert!(env.contains("KEEP_ME=yes"), "unrelated env must survive");
}

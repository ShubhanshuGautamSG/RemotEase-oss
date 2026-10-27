//! Remote agent shells — `ShellManager::open_remote`.
//!
//! The box side is the scripted in-process russh server from
//! `remotease-ssh` (registry calls `ssh.probe`/`ssh.exec` reach it for
//! real); the spawned `ssh -tt -R …` transport is a fixture `ssh` binary
//! on the manager's CLI search path that records its argv and stays
//! alive. No real `ssh` connects anywhere.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::Jobs;
use remotease_mcp::McpHttpTransport;
use remotease_registry::{Actor, Registry};
use remotease_secrets::{SecretKind, SecretStore, SecretString};
use remotease_shell::{CliKind, OpenOpts, ShellError, ShellManager};
use remotease_ssh::testserver::{ExecResult, TestServer};
use tempfile::{TempDir, tempdir};

/// Loopback bind the `-R` forward must point back at (argv-visible only —
/// nothing is bound in tests).
const API_BIND: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18931);

struct Rig {
    _dirs: (TempDir, TempDir, TempDir),
    manager: ShellManager,
    transport: McpHttpTransport,
    server: TestServer,
    inventory: Inventory,
    secrets: Arc<SecretStore>,
    /// Path the fixture `ssh` writes its argv to.
    argv_file: std::path::PathBuf,
    vps_id: i64,
}

/// The scripted remote shell: every command exits 0; `uname -sm` answers
/// like a real box so `ssh.probe` reports `reachable`.
fn scripted(cmd: &str, _prior: &[String]) -> (u32, String, String) {
    if cmd == "uname -sm" {
        (0, "Linux x86_64\n".to_string(), String::new())
    } else {
        (0, String::new(), String::new())
    }
}

/// Write an executable `ssh` fixture into `dir` running `script`.
fn write_fake_ssh(dir: &Path, script: &str) {
    let path = dir.join("ssh");
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Fixture `ssh` body: record argv at `argv_file` (one arg per line),
/// then block until killed — a healthy remote session.
fn ssh_stays_alive(argv_file: &Path) -> String {
    format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nwhile :; do sleep 1; done\n",
        argv_file.display()
    )
}

/// Stand up the registry with the real platform caps (a `REMOTEASE_HOME`
/// temp dir confines `sys.*` writes), a scripted sshd as the box, and a
/// ShellManager holding a fake-`ssh` search path + an MCP transport.
async fn rig() -> Rig {
    rig_with(scripted, ssh_stays_alive).await
}

/// `rig` with the box's exec script and the fixture `ssh`'s body both
/// chosen by the test — `ssh_body` receives the argv-record path and
/// returns the script to install on the manager's search path.
async fn rig_with(
    server_script: impl Fn(&str, &[String]) -> ExecResult + Send + Sync + 'static,
    ssh_body: impl FnOnce(&Path) -> String,
) -> Rig {
    let data = tempdir().unwrap();
    let home = tempdir().unwrap();
    let fakebin = tempdir().unwrap();
    let argv_file = data.path().join("ssh-argv.txt");
    write_fake_ssh(fakebin.path(), &ssh_body(&argv_file));

    let inventory = Inventory::open(&data.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = Arc::new(
        SecretStore::open(
            &data.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        data.path().join("job-logs"),
    );
    let registry = Registry::new(
        inventory.clone(),
        secrets.clone(),
        Arc::new(jobs.detached()),
    );
    jobs.attach_registry(registry.clone());
    remotease_platform_caps::register_with_home(&registry, Some(home.path().to_path_buf()));

    let server = TestServer::start_scripted("pw", true, server_script).await;
    let key_ref = secrets
        .put(SecretKind::SshKey, server.client_key_pem().as_bytes())
        .unwrap();
    let vps_id = inventory
        .add_vps(NewVps {
            name: "box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: server.addr.port(),
            ssh_user: "deploy".to_string(),
            key_ref: Some(key_ref),
            password_ref: None,
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let transport = McpHttpTransport::new(registry.clone(), inventory.clone());
    let manager = ShellManager::new(registry, inventory.clone(), jobs, data.path().to_path_buf())
        .with_cli_search_path(fakebin.path().as_os_str().to_os_string())
        .with_mcp_transport(transport.clone(), API_BIND);
    Rig {
        _dirs: (data, home, fakebin),
        manager,
        transport,
        server,
        inventory,
        secrets,
        argv_file,
        vps_id,
    }
}

/// How many times the fixture `ssh` ran, from the `---` markers each
/// invocation prepends to the argv file.
fn spawn_attempts(rig: &Rig) -> usize {
    std::fs::read_to_string(&rig.argv_file)
        .map(|raw| raw.lines().filter(|l| *l == "---").count())
        .unwrap_or(0)
}

/// How many bootstrap `ssh.exec` calls wrote this shell's `mcp-<id>.json`
/// on the box.
fn bootstrap_writes(rig: &Rig) -> usize {
    rig.server
        .executed_commands()
        .into_iter()
        .filter(|c| c.contains("\"$HOME/.remotease/mcp-"))
        .count()
}

/// Poll for the fixture `ssh`'s argv dump; the spawn is async under a pty.
async fn argv(rig: &Rig) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(raw) = std::fs::read_to_string(&rig.argv_file)
            && !raw.is_empty()
        {
            return raw.lines().map(str::to_owned).collect();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "fixture ssh never recorded its argv"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The session-scoped token the bootstrap wrote into the box's
/// `~/.remotease/mcp-<id>.json` — recovered by decoding the base64 the
/// `ssh.exec` bootstrap was handed.
fn remote_token(rig: &Rig) -> String {
    let marker = "\"$HOME/.remotease/mcp-";
    let cmd = rig
        .server
        .executed_commands()
        .into_iter()
        .find(|c| c.contains(marker))
        .expect("bootstrap never wrote mcp.json");
    let b64 = cmd
        .split('\'')
        .nth(1)
        .expect("bootstrap payload not single-quoted");
    use base64::Engine;
    let json = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("bootstrap payload not base64"),
    )
    .expect("bootstrap payload not utf8");
    let doc: serde_json::Value = serde_json::from_str(&json).unwrap();
    doc["mcpServers"]["remotease"]["url"]
        .as_str()
        .expect("mcp.json has no remotease url")
        .rsplit('/')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn remote_shell_spawns_ssh_tt_with_managed_forward() {
    let rig = rig().await;
    let id = rig
        .manager
        .open_remote(Actor::Human, rig.vps_id, CliKind::Claude, Some("/srv/app"))
        .await
        .unwrap();

    let argv = argv(&rig).await;
    assert!(argv.iter().any(|a| a == "-tt"), "argv: {argv:?}");
    assert!(argv.iter().any(|a| a == "-i"), "argv: {argv:?}");
    for needle in [
        "StrictHostKeyChecking=yes",
        "GlobalKnownHostsFile=/dev/null",
        "BatchMode=yes",
        "ExitOnForwardFailure=yes",
    ] {
        assert!(
            argv.iter().any(|a| a == needle),
            "missing {needle}: {argv:?}"
        );
    }
    let kh = argv
        .iter()
        .find_map(|a| a.strip_prefix("UserKnownHostsFile="))
        .expect("no UserKnownHostsFile");
    assert!(
        kh.ends_with(&format!("vps-{}.known_hosts", rig.vps_id)),
        "known_hosts must be the managed pin file: {kh}"
    );
    assert!(
        argv.iter()
            .any(|a| a.ends_with(&format!("keys/vps-{}", rig.vps_id))),
        "keyfile must be the managed vps key: {argv:?}"
    );
    let forward = argv
        .iter()
        .position(|a| a == "-R")
        .map(|i| argv[i + 1].as_str())
        .expect("no -R forward");
    let parts: Vec<&str> = forward.split(':').collect();
    assert_eq!(parts.len(), 4, "-R spec malformed: {forward}");
    assert_eq!(parts[0], "127.0.0.1", "-R must bind loopback: {forward}");
    assert_eq!(parts[2], "127.0.0.1", "-R must target loopback: {forward}");
    assert_eq!(
        parts[3],
        API_BIND.port().to_string(),
        "-R must reach the API port: {forward}"
    );
    let fwd_port: u16 = parts[1].parse().expect("forward port not numeric");
    assert!(
        (40000..=60000).contains(&fwd_port),
        "forward port out of range: {forward}"
    );
    let ssh_port = rig.server.addr.port().to_string();
    assert!(
        argv.windows(2).any(|w| w[0] == "-p" && w[1] == ssh_port),
        "missing -p {ssh_port}: {argv:?}"
    );
    assert!(
        argv.iter().any(|a| a == "deploy@127.0.0.1"),
        "missing user@host: {argv:?}"
    );
    let remote_cmd = argv.last().unwrap();
    assert!(
        remote_cmd.contains("cd '/srv/app'")
            && remote_cmd.contains("env")
            && remote_cmd.contains("REMOTEASE_MCP_CONFIG")
            && remote_cmd.contains("REMOTEASE_CONTEXT")
            && remote_cmd.contains("claude")
            && remote_cmd.contains("--mcp-config"),
        "remote command: {remote_cmd}"
    );

    // The bootstrap wrote mcp.json + context.md to the box via ssh.exec —
    // and the minted token inside mcp.json resolves to this shell.
    let token = remote_token(&rig);
    assert_eq!(
        rig.transport.resolve(&token).as_deref(),
        Some(id.0.as_str())
    );
    assert!(
        rig.server
            .executed_commands()
            .iter()
            .any(|c| c.contains("\"$HOME/.remotease/context-")),
        "bootstrap never wrote context.md"
    );

    // Close kills the pty child and revokes the session token.
    rig.manager.close(&id).await.unwrap();
    assert_eq!(rig.transport.resolve(&token), None, "token not revoked");
}

#[tokio::test]
async fn os_user_with_own_key_credential_connects_directly() {
    let rig = rig().await;
    let alice_key_ref = rig
        .secrets
        .put(SecretKind::SshKey, rig.server.client_key_pem().as_bytes())
        .unwrap();
    rig.inventory
        .put_user_credential(rig.vps_id, "alice", Some(&alice_key_ref), None)
        .await
        .unwrap();

    let opts = OpenOpts {
        os_user: Some("alice".to_string()),
        ..Default::default()
    };
    rig.manager
        .open_remote_opts(Actor::Human, rig.vps_id, CliKind::Sh, None, opts)
        .await
        .unwrap();

    let argv = argv(&rig).await;
    assert!(
        argv.iter().any(|a| a == "alice@127.0.0.1"),
        "direct login must use alice, not the box's ssh_user: {argv:?}"
    );
    let remote_cmd = argv.last().unwrap();
    assert!(
        !remote_cmd.starts_with("sudo"),
        "direct credential must not sudo-wrap the command: {remote_cmd}"
    );
}

#[tokio::test]
async fn os_user_without_credential_falls_back_to_sudo() {
    let rig = rig().await;

    let opts = OpenOpts {
        os_user: Some("alice".to_string()),
        ..Default::default()
    };
    rig.manager
        .open_remote_opts(Actor::Human, rig.vps_id, CliKind::Sh, None, opts)
        .await
        .unwrap();

    let argv = argv(&rig).await;
    // The login identity is still the box's orchestration user.
    assert!(
        argv.iter().any(|a| a == "deploy@127.0.0.1"),
        "sudo fallback must still log in as ssh_user: {argv:?}"
    );
    let remote_cmd = argv.last().unwrap();
    assert!(
        remote_cmd.starts_with("sudo -u alice -H bash -c '"),
        "remote command must sudo-wrap for alice: {remote_cmd}"
    );

    // The bootstrap write also ran with user:"alice" — the executed
    // command on the box is sudo-wrapped so mcp-*.json lands in
    // alice's $HOME, not deploy's.
    let bootstrap = rig
        .server
        .executed_commands()
        .into_iter()
        .find(|c| c.contains("\"$HOME/.remotease/mcp-"))
        .expect("bootstrap never ran");
    assert!(
        bootstrap.starts_with("sudo -u 'alice' -H bash -c "),
        "bootstrap exec must run via sudo for alice: {bootstrap}"
    );
}

#[tokio::test]
async fn remote_shell_defaults_cwd_to_remote_home() {
    let rig = rig().await;
    let id = rig
        .manager
        .open_remote(Actor::Human, rig.vps_id, CliKind::Sh, None)
        .await
        .unwrap();
    let argv = argv(&rig).await;
    let remote_cmd = argv.last().unwrap();
    // Bare `cd` lands the remote shell in the SSH user's home.
    assert!(
        remote_cmd.starts_with("cd && ") || remote_cmd.starts_with("cd "),
        "default cwd must be the remote home: {remote_cmd}"
    );
    rig.manager.close(&id).await.unwrap();
}

#[tokio::test]
async fn reaped_remote_shell_revokes_its_token() {
    // A fixture ssh that lives until its stopfile appears, then exits —
    // a remote connection that dies after the open settled. The session
    // reaper must still revoke the minted token.
    let rig = rig_with(scripted, |argv_file: &Path| {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{0}\"\n\
             while [ ! -f \"{0}.stop\" ]; do sleep 0.1; done\n",
            argv_file.display()
        )
    })
    .await;
    let id = rig
        .manager
        .open_remote(Actor::Human, rig.vps_id, CliKind::Sh, None)
        .await
        .unwrap();
    let token = remote_token(&rig);
    assert_eq!(
        rig.transport.resolve(&token).as_deref(),
        Some(id.0.as_str())
    );

    std::fs::write(format!("{}.stop", rig.argv_file.display()), "").unwrap();
    let revoked = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if rig.transport.resolve(&token).is_none() && rig.manager.session(&id).is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(
        revoked.is_ok(),
        "dead remote shell was never reaped/token never revoked"
    );
}

/// A fixture `ssh` that dies right after recording argv stands in for
/// the asynchronous kill `ExitOnForwardFailure` deals a spawned ssh when
/// the box-side `-R` bind is lost — `PtySession::spawn` returned Ok, the
/// child exited behind it.
fn ssh_dies_early(argv_file: &Path, attempts_before_living: usize) -> String {
    format!(
        "#!/bin/sh\nprintf '%s\\n' '---' \"$@\" >> \"{0}\"\n\
         if [ \"$(grep -c '^---$' \"{0}\")\" -le {1} ]; then\n\
         echo 'Warning: remote port forwarding failed for listen port'\n\
         exit 1\n\
         fi\n\
         while :; do sleep 1; done\n",
        argv_file.display(),
        attempts_before_living,
    )
}

#[tokio::test]
async fn remote_shell_retries_spawn_when_ssh_dies_inside_settle_window() {
    // The first spawned ssh exits immediately — the async kill a lost
    // box-side `-R` bind deals via ExitOnForwardFailure, which is the
    // collision the forward-port retry exists for. `open_remote` must
    // see the early exit, draw a fresh port, re-bootstrap `mcp.json`,
    // and spawn again — not register a session that is already dead.
    let rig = rig_with(scripted, |argv_file: &Path| ssh_dies_early(argv_file, 1)).await;

    let id = rig
        .manager
        .open_remote(Actor::Human, rig.vps_id, CliKind::Claude, None)
        .await
        .unwrap();

    assert_eq!(spawn_attempts(&rig), 2, "expected one retry");
    assert_eq!(
        bootstrap_writes(&rig),
        2,
        "each attempt re-bootstraps mcp.json with its own port"
    );
    rig.manager.close(&id).await.unwrap();
}

#[tokio::test]
async fn remote_shell_fails_and_revokes_token_when_spawn_attempts_exhausted() {
    // Every spawned ssh dies inside the settle window: the open fails
    // after the bounded retry and the minted token is revoked.
    let rig = rig_with(scripted, |argv_file: &Path| ssh_dies_early(argv_file, 99)).await;

    let err = rig
        .manager
        .open_remote(Actor::Human, rig.vps_id, CliKind::Claude, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ShellError::Pty(_)),
        "expected Pty error from an exhausted spawn, got {err:?}"
    );

    assert_eq!(spawn_attempts(&rig), 2, "spawn must be bounded to a retry");
    let token = remote_token(&rig);
    assert_eq!(
        rig.transport.resolve(&token),
        None,
        "minted token must be revoked when the open fails"
    );
}

#[tokio::test]
async fn remote_shell_revokes_token_when_bootstrap_fails() {
    // The box answers probes but the bootstrap `ssh.exec` write fails:
    // the token minted for the open must be revoked on the way out.
    let rig = rig_with(
        |cmd, _| {
            if cmd == "uname -sm" {
                (0, "Linux x86_64\n".to_string(), String::new())
            } else if cmd.contains("/.remotease/") {
                (23, String::new(), "read-only file system".to_string())
            } else {
                (0, String::new(), String::new())
            }
        },
        ssh_stays_alive,
    )
    .await;

    let err = rig
        .manager
        .open_remote(Actor::Human, rig.vps_id, CliKind::Claude, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ShellError::VpsUnreachable { .. }),
        "expected VpsUnreachable, got {err:?}"
    );
    let token = remote_token(&rig);
    assert_eq!(
        rig.transport.resolve(&token),
        None,
        "minted token must be revoked when the bootstrap fails"
    );
    assert!(
        !rig.argv_file.exists(),
        "fixture ssh ran despite the failed bootstrap"
    );
}

#[tokio::test]
async fn remote_shell_fails_clean_when_host_has_no_ssh() {
    let data = tempdir().unwrap();
    let empty = tempdir().unwrap();
    let inventory = Inventory::open(&data.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = Arc::new(
        SecretStore::open(
            &data.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        data.path().join("job-logs"),
    );
    let registry = Registry::new(
        inventory.clone(),
        secrets.clone(),
        Arc::new(jobs.detached()),
    );
    let transport = McpHttpTransport::new(registry.clone(), inventory.clone());
    let manager = ShellManager::new(registry, inventory.clone(), jobs, data.path().to_path_buf())
        .with_cli_search_path(empty.path().as_os_str().to_os_string())
        .with_mcp_transport(transport, API_BIND);

    let err = manager
        .open_remote(Actor::Human, 1, CliKind::Claude, None)
        .await
        .unwrap_err();
    match err {
        ShellError::CliNotInstalled { name, install_hint } => {
            assert_eq!(name, "ssh");
            assert!(!install_hint.is_empty());
        }
        other => panic!("expected CliNotInstalled for ssh, got {other:?}"),
    }
}

#[tokio::test]
async fn remote_shell_requires_configured_transport() {
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = Arc::new(
        SecretStore::open(
            &dir.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        dir.path().join("job-logs"),
    );
    let registry = Registry::new(
        inventory.clone(),
        secrets.clone(),
        Arc::new(jobs.detached()),
    );
    let manager = ShellManager::new(registry, inventory.clone(), jobs, dir.path().to_path_buf());

    let err = manager
        .open_remote(Actor::Human, 1, CliKind::Claude, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ShellError::RemoteNotConfigured),
        "expected RemoteNotConfigured, got {err:?}"
    );
}

#[tokio::test]
async fn remote_shell_fails_clean_on_unreachable_box() {
    let rig = rig().await;
    // A row pointing at a port with no listener: verify_probe cannot
    // connect, so `ssh.probe` reports reachable=false and open_remote must
    // fail before any bootstrap runs.
    let dead_port = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let key_ref = rig
        .secrets
        .put(SecretKind::SshKey, rig.server.client_key_pem().as_bytes())
        .unwrap();
    let dead_id = rig
        .inventory
        .add_vps(NewVps {
            name: "deadbox".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: dead_port,
            ssh_user: "deploy".to_string(),
            key_ref: Some(key_ref),
            password_ref: None,
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let err = rig
        .manager
        .open_remote(Actor::Human, dead_id, CliKind::Claude, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ShellError::VpsUnreachable { .. }),
        "expected VpsUnreachable, got {err:?}"
    );
    // Nothing was bootstrapped or spawned for the dead box.
    assert!(
        !rig.argv_file.exists(),
        "fixture ssh ran for an unreachable box"
    );
}

#[tokio::test]
async fn remote_shell_requires_key_credential() {
    let rig = rig().await;
    // Password-only box: a remote shell needs the managed keyfile.
    let password_ref = rig
        .secrets
        .put(SecretKind::Password, b"box-password")
        .unwrap();
    let pw_id = rig
        .inventory
        .add_vps(NewVps {
            name: "pwbox".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ssh_port: rig.server.addr.port(),
            ssh_user: "deploy".to_string(),
            key_ref: None,
            password_ref: Some(password_ref),
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let err = rig
        .manager
        .open_remote(Actor::Human, pw_id, CliKind::Claude, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ShellError::InvalidInput(_)),
        "expected InvalidInput for a password-only box, got {err:?}"
    );
    assert!(
        !rig.argv_file.exists(),
        "fixture ssh ran for a box without a key"
    );
}

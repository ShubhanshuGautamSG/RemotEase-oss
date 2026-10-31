use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::Jobs;
use remotease_registry::Registry;
use remotease_secrets::{SecretKind, SecretStore, SecretString};
use remotease_shell::{CliKind, OpenOpts, PtyEvent, PtySession, ShellError, ShellManager};

/// Material the context doc must never carry — a stand-in for any secret the
/// agent could otherwise exfiltrate.
const SECRET_MATERIAL: &str = "correct-horse-battery-staple";

async fn services(dir: &Path) -> (ShellManager, Arc<SecretStore>, Inventory) {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let secrets_dir = dir.join("secrets");
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&secrets_dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    let secrets = Arc::new(secrets);
    let jobs = Jobs::new(inventory.clone(), secrets.clone(), dir.join("job-logs"));
    let registry = Registry::new(
        inventory.clone(),
        secrets.clone(),
        Arc::new(jobs.detached()),
    );
    jobs.attach_registry(registry.clone());
    let manager = ShellManager::new(registry, inventory.clone(), jobs.clone(), dir.to_path_buf());
    (manager, secrets, inventory)
}

#[tokio::test]
async fn context_doc_lists_vps_and_never_leaks_secret_material() {
    let dir = tempfile::tempdir().unwrap();
    let (manager, secrets, inventory) = services(dir.path()).await;

    let secret_ref = secrets
        .put(SecretKind::Password, SECRET_MATERIAL.as_bytes())
        .unwrap();
    inventory
        .add_vps(NewVps {
            name: "vultr-fra-1".to_string(),
            provider: Some("vultr".to_string()),
            ip: "203.0.113.10".parse().unwrap(),
            ssh_port: 22,
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: Some(secret_ref),
            external_id: None,
        })
        .await
        .unwrap();

    let id = manager.open(CliKind::Sh, dir.path()).await.unwrap();
    let context = std::fs::read_to_string(dir.path().join("context.md")).unwrap();
    assert!(
        context.contains("vultr-fra-1"),
        "context doc should name the imported vps:\n{context}"
    );
    assert!(
        !context.contains(SECRET_MATERIAL),
        "context doc leaked secret material:\n{context}"
    );
    manager.close(&id).await.unwrap();
}

#[tokio::test]
async fn sh_shell_round_trips_written_input() {
    let dir = tempfile::tempdir().unwrap();
    let (manager, _secrets, _inventory) = services(dir.path()).await;

    let id = manager.open(CliKind::Sh, dir.path()).await.unwrap();
    let session = manager.session(&id).expect("open shell has a session");
    let mut rx = session.subscribe();

    session.write(b"echo sentinel42\n").await.unwrap();

    let mut collected = Vec::new();
    let found = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match rx.recv().await {
                Ok(PtyEvent::Output(bytes)) => {
                    collected.extend_from_slice(&bytes);
                    if String::from_utf8_lossy(&collected).contains("sentinel42") {
                        return true;
                    }
                }
                Ok(PtyEvent::Exited) | Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        found,
        "pty output never echoed sentinel42; got: {}",
        String::from_utf8_lossy(&collected)
    );
    manager.close(&id).await.unwrap();
}

#[tokio::test]
async fn mcp_fragment_runs_remotease_mcp_against_the_same_data_dir() {
    let dir = tempfile::tempdir().unwrap();
    let (manager, _secrets, _inventory) = services(dir.path()).await;

    let id = manager.open(CliKind::Sh, dir.path()).await.unwrap();

    let raw = std::fs::read_to_string(dir.path().join("remotease.mcp.json")).unwrap();
    let fragment: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let server = &fragment["mcpServers"]["remotease"];
    assert!(
        server["command"].as_str().is_some_and(|c| !c.is_empty()),
        "mcp fragment has no command: {raw}"
    );
    // The spawned process must reach the `mcp` subcommand and open the
    // same data dir the serving platform uses.
    let args: Vec<&str> = server["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a.as_str())
        .collect();
    assert_eq!(
        args,
        vec!["--data-dir", dir.path().to_str().unwrap(), "mcp",],
        "mcp fragment args: {raw}"
    );
    manager.close(&id).await.unwrap();
}

#[tokio::test]
async fn pty_output_before_first_subscribe_does_not_kill_the_reader() {
    // Regression: broadcast::send errors when there are no active
    // receivers; a chunk emitted before the first subscribe must not
    // permanently kill the reader thread.
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let program = Path::new("/bin/sh");
    #[cfg(not(unix))]
    let program = Path::new("cmd");
    let session = PtySession::spawn(program, &[], dir.path(), &[]).unwrap();

    session.write(b"echo first\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut rx = session.subscribe();
    session.write(b"echo second99\n").await.unwrap();

    let got = tokio::time::timeout(Duration::from_secs(60), async {
        let mut collected = Vec::new();
        loop {
            match rx.recv().await {
                Ok(PtyEvent::Output(bytes)) => {
                    collected.extend_from_slice(&bytes);
                    if String::from_utf8_lossy(&collected).contains("second99") {
                        return true;
                    }
                }
                Ok(PtyEvent::Exited) | Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(got, "pty reader died after a no-receiver send");
    session.kill().await;
}

#[tokio::test]
async fn exited_shell_is_reaped_from_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let (manager, _secrets, _inventory) = services(dir.path()).await;

    let id = manager.open(CliKind::Sh, dir.path()).await.unwrap();
    let session = manager.session(&id).expect("open shell has a session");
    session.write(b"exit\n").await.unwrap();

    let gone = tokio::time::timeout(Duration::from_secs(60), async {
        while manager.session(&id).is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .is_ok();
    assert!(gone, "exited shell was never reaped from sessions");
}

#[tokio::test]
async fn missing_cli_binary_errors_with_install_hint() {
    let dir = tempfile::tempdir().unwrap();
    let (manager, _secrets, _inventory) = services(dir.path()).await;
    // An empty search path guarantees no CLI binary resolves.
    let empty = tempfile::tempdir().unwrap();
    let manager = manager.with_cli_search_path(empty.path().as_os_str().to_os_string());

    let err = manager.open(CliKind::Claude, dir.path()).await.unwrap_err();
    match err {
        ShellError::CliNotInstalled { name, install_hint } => {
            assert_eq!(name, "claude");
            assert!(!install_hint.is_empty());
        }
        other => panic!("expected CliNotInstalled, got {other:?}"),
    }
}

/// A stub `name` CLI that records its argv (NUL-separated) and cwd, then
/// parks — so the test can inspect exactly how operator mode spawned it.
#[cfg(unix)]
fn stub_cli(bin_dir: &Path, name: &str, record_dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let script = format!(
        "#!/bin/sh\nprintf '%s\\0' \"$@\" > '{rec}/args'\nprintf '%s' \"$GEMINI_CLI_TRUST_WORKSPACE\" > '{rec}/trust'\npwd > '{rec}/cwd'\nexec /bin/sleep 30\n",
        rec = record_dir.display()
    );
    let path = bin_dir.join(name);
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
async fn wait_for_file(path: &Path) -> String {
    for _ in 0..200 {
        if let Ok(s) = std::fs::read_to_string(path)
            && !s.is_empty()
        {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{} never appeared", path.display());
}

#[cfg(unix)]
async fn operator_services(
    dir: &Path,
    bin_dir: &Path,
) -> (ShellManager, Arc<SecretStore>, Inventory) {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let secrets_dir = dir.join("secrets");
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&secrets_dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    let secrets = Arc::new(secrets);
    let jobs = Jobs::new(inventory.clone(), secrets.clone(), dir.join("job-logs"));
    let registry = Registry::new(
        inventory.clone(),
        secrets.clone(),
        Arc::new(jobs.detached()),
    );
    jobs.attach_registry(registry.clone());
    // Real platform capabilities, so the brief carries a real catalog.
    let _forwards = remotease_platform_caps::register(&registry);
    let manager = ShellManager::new(registry, inventory.clone(), jobs.clone(), dir.to_path_buf())
        .with_cli_search_path(bin_dir.as_os_str().to_owned());
    (manager, secrets, inventory)
}

#[cfg(unix)]
#[tokio::test]
async fn operator_mode_locks_claude_to_remotease_tools_in_an_isolated_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let rec = dir.path().join("rec");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&rec).unwrap();
    stub_cli(&bin, "claude", &rec);
    let (manager, secrets, _inv) = operator_services(dir.path(), &bin).await;
    // A secret in the store must never reach the brief.
    let _ = secrets
        .put(SecretKind::Password, SECRET_MATERIAL.as_bytes())
        .unwrap();

    let (id, info) = manager.open_operator(CliKind::Claude).await.unwrap();
    assert!(info.mcp && info.restricted);

    let args: Vec<String> = wait_for_file(&rec.join("args"))
        .await
        .split('\0')
        .map(str::to_owned)
        .collect();
    let has = |a: &str| args.iter().any(|x| x == a);
    assert!(has("--mcp-config") && has("--strict-mcp-config"));
    let tools_at = args.iter().position(|a| a == "--tools").unwrap();
    assert_eq!(args[tools_at + 1], "", "built-in tools are switched off");
    assert!(has("--allowedTools") && has("mcp__remotease"));
    let brief_at = args
        .iter()
        .position(|a| a == "--append-system-prompt")
        .unwrap();
    let brief = &args[brief_at + 1];
    assert!(brief.contains("You are the Remotease operator"));
    assert!(brief.contains("### ssh"), "catalog lists real capabilities");
    assert!(brief.contains("`ssh.probe`"));
    assert!(!brief.contains(SECRET_MATERIAL));

    // Spawned inside the per-session workspace, not the data dir or home.
    let cwd = wait_for_file(&rec.join("cwd")).await;
    let cwd = std::fs::canonicalize(cwd.trim()).unwrap();
    assert!(cwd.starts_with(std::fs::canonicalize(dir.path().join("operator")).unwrap()));
    // The stub CLI exits right after recording its args, so on a fast box the
    // session may already be reaped; closing is only cleanup here.
    let _ = manager.close(&id).await;
}

#[cfg(unix)]
#[tokio::test]
async fn operator_mode_gives_devin_a_project_mcp_config_and_rule() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let rec = dir.path().join("rec");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&rec).unwrap();
    stub_cli(&bin, "devin", &rec);
    let (manager, _secrets, _inv) = operator_services(dir.path(), &bin).await;

    let (id, info) = manager.open_operator(CliKind::Devin).await.unwrap();
    assert!(info.mcp && !info.restricted, "devin keeps its own tools");

    let cwd = wait_for_file(&rec.join("cwd")).await;
    let ws = std::path::PathBuf::from(cwd.trim());
    let mcp = std::fs::read_to_string(ws.join(".devin/mcp_config.json")).unwrap();
    assert!(mcp.contains("\"remotease\"") && mcp.contains("mcp"));
    let rule = std::fs::read_to_string(ws.join(".windsurf/rules/remotease.md")).unwrap();
    assert!(rule.contains("You are the Remotease operator"));
    // The stub CLI exits on its own; closing a reaped session is cleanup.
    let _ = manager.close(&id).await;
}

#[cfg(unix)]
#[tokio::test]
async fn operator_mode_wires_gemini_to_remotease_in_a_trusted_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let rec = dir.path().join("rec");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&rec).unwrap();
    stub_cli(&bin, "gemini", &rec);
    let (manager, _secrets, _inv) = operator_services(dir.path(), &bin).await;

    let (id, info) = manager.open_operator(CliKind::Gemini).await.unwrap();
    assert!(info.mcp && !info.restricted);

    let cwd = wait_for_file(&rec.join("cwd")).await;
    let ws = std::path::PathBuf::from(cwd.trim());
    let args = wait_for_file(&rec.join("args")).await;
    let args: Vec<&str> = args.split('\0').filter(|a| !a.is_empty()).collect();
    assert_eq!(args, ["--allowed-mcp-server-names", "remotease"]);
    // Without this Gemini never starts project MCP servers.
    assert_eq!(std::fs::read_to_string(rec.join("trust")).unwrap(), "true");
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(ws.join(".gemini/settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["mcpServers"]["remotease"]["trust"], true);
    assert!(ws.join("GEMINI.md").exists());
    // The stub CLI exits on its own; closing a reaped session is cleanup.
    let _ = manager.close(&id).await;
}

#[cfg(unix)]
#[tokio::test]
async fn operator_mode_passes_codex_the_server_as_config_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let rec = dir.path().join("rec");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&rec).unwrap();
    stub_cli(&bin, "codex", &rec);
    let (manager, _secrets, _inv) = operator_services(dir.path(), &bin).await;

    let (id, info) = manager.open_operator(CliKind::Codex).await.unwrap();
    assert!(info.mcp && !info.restricted);

    let args = wait_for_file(&rec.join("args")).await;
    let args: Vec<&str> = args.split('\0').filter(|a| !a.is_empty()).collect();
    assert_eq!(args.len(), 4, "{args:?}");
    assert_eq!(args[0], "-c");
    assert!(
        args[1].starts_with("mcp_servers.remotease.command=\""),
        "{args:?}"
    );
    assert!(
        args[3].starts_with("mcp_servers.remotease.args=[") && args[3].ends_with(",\"mcp\"]"),
        "{args:?}"
    );
    // Codex itself never sees a trust variable meant for Gemini.
    assert_eq!(std::fs::read_to_string(rec.join("trust")).unwrap(), "");
    // The stub CLI exits on its own; closing a reaped session is cleanup.
    let _ = manager.close(&id).await;
}

#[cfg(unix)]
#[tokio::test]
async fn operator_shell_gets_its_own_mcp_token_revoked_on_close() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let rec = dir.path().join("rec");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&rec).unwrap();
    stub_cli(&bin, "claude", &rec);
    let inventory = Inventory::open(&dir.path().join("inventory.db"))
        .await
        .unwrap();
    let secrets_dir = dir.path().join("secrets");
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&secrets_dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    let secrets = Arc::new(secrets);
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        dir.path().join("job-logs"),
    );
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    let transport = remotease_mcp::McpHttpTransport::new(registry.clone(), inventory.clone());
    let manager = ShellManager::new(registry, inventory, jobs, dir.path().to_path_buf())
        .with_cli_search_path(bin.as_os_str().to_owned())
        .with_mcp_transport(transport.clone(), "127.0.0.1:7480".parse().unwrap());

    let (id, info) = manager.open_operator(CliKind::Claude).await.unwrap();
    assert!(info.mcp && info.restricted);

    let cwd = wait_for_file(&rec.join("cwd")).await;
    let ws = std::path::PathBuf::from(cwd.trim());
    let cfg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(ws.join("remotease.mcp.json")).unwrap())
            .unwrap();
    let url = cfg["mcpServers"]["remotease"]["url"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(cfg["mcpServers"]["remotease"]["type"], "http");
    let token = url
        .strip_prefix("http://127.0.0.1:7480/mcp/")
        .expect("per-shell MCP URL");
    // The token is live and bound to exactly this shell.
    assert_eq!(transport.resolve(token).as_deref(), Some(id.0.as_str()));
    // The CLI was pointed at the workspace config, never the shared stdio one.
    let args = wait_for_file(&rec.join("args")).await;
    let config_args = args.split('\0').collect::<Vec<_>>();
    let mcp_config = config_args
        .windows(2)
        .find(|pair| pair[0] == "--mcp-config")
        .expect("MCP config argument");
    assert!(
        std::path::Path::new(mcp_config[1]).canonicalize().unwrap()
            == ws.join("remotease.mcp.json").canonicalize().unwrap(),
        "MCP config argument {:?} must resolve to the operator workspace config",
        mcp_config[1]
    );

    // The stub CLI exits on its own; closing a reaped session is cleanup.
    let _ = manager.close(&id).await;
    assert_eq!(
        transport.resolve(token),
        None,
        "closing the shell revokes its token"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn operator_mode_rejects_a_plain_shell() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let (manager, _s, _i) = operator_services(dir.path(), &bin).await;
    let err = manager.open_operator(CliKind::Sh).await.unwrap_err();
    assert!(matches!(err, ShellError::InvalidInput(_)), "{err:?}");
}

#[tokio::test]
async fn open_records_history_and_list_reports_cwd_and_order() {
    let dir = tempfile::tempdir().unwrap();
    let (manager, _secrets, inventory) = services(dir.path()).await;

    let a = manager.open(CliKind::Sh, dir.path()).await.unwrap();
    let b = manager.open(CliKind::Sh, dir.path()).await.unwrap();
    let listed = manager.list();
    assert_eq!(listed.len(), 2);
    assert!(listed[0].seq < listed[1].seq, "list is oldest-first by seq");
    assert_eq!(listed[1].id, b.0);
    assert_eq!(
        listed[0].cwd.as_deref(),
        Some(dir.path().to_string_lossy().as_ref())
    );
    assert!(listed[0].history_id.is_some());

    let rows = inventory.shell_history().list().await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].name.starts_with("sh"));
    assert!(rows.iter().all(|r| r.ended_at.is_none()));

    manager.close(&a).await.unwrap();
    let rows = inventory.shell_history().list().await.unwrap();
    assert_eq!(rows.iter().filter(|r| r.ended_at.is_some()).count(), 1);
    manager.close(&b).await.unwrap();
}

#[tokio::test]
async fn reopening_a_history_row_reuses_it_instead_of_adding_one() {
    let dir = tempfile::tempdir().unwrap();
    let (manager, _secrets, inventory) = services(dir.path()).await;

    let a = manager.open(CliKind::Sh, dir.path()).await.unwrap();
    let hid = manager.list()[0].history_id.unwrap();
    manager.close(&a).await.unwrap();
    assert!(
        inventory
            .shell_history()
            .get(hid)
            .await
            .unwrap()
            .unwrap()
            .ended_at
            .is_some()
    );

    let opts = OpenOpts {
        history_id: Some(hid),
        name: None,
        os_user: None,
    };
    let again = manager
        .open_opts(CliKind::Sh, dir.path(), opts)
        .await
        .unwrap();
    assert_eq!(manager.list()[0].history_id, Some(hid));
    let rows = inventory.shell_history().list().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].ended_at.is_none(), "reopen clears ended_at");
    manager.close(&again).await.unwrap();
}

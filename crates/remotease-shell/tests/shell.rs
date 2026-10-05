use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::Jobs;
use remotease_registry::Registry;
use remotease_secrets::{SecretKind, SecretStore, SecretString};
use remotease_shell::{CliKind, PtyEvent, PtySession, ShellError, ShellManager};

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

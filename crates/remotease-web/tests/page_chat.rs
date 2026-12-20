use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use remotease_inventory::{AssistantMessageState, Inventory};
use remotease_jobs::Jobs;
use remotease_mcp::McpHttpTransport;
use remotease_registry::Registry;
use remotease_secrets::{SecretStore, SecretString};
use remotease_shell::chat::{ChatPageKey, PageChatConversation, PageChatManager};
use remotease_web::AppState;
use tower::ServiceExt;

const TOKEN: &str = "page-chat-session-token";

async fn app(dir: &Path) -> (axum::Router, Inventory) {
    let (app, inventory, _) = app_with_cli(dir, None).await;
    (app, inventory)
}

async fn app_with_cli(
    dir: &Path,
    cli_search_path: Option<OsString>,
) -> (axum::Router, Inventory, PageChatManager) {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let secrets_dir = dir.join("secrets");
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&secrets_dir, &SecretString::from("pw".to_string()))
    })
    .await
    .unwrap()
    .unwrap();
    let secrets = Arc::new(secrets);
    let jobs = Jobs::new(inventory.clone(), secrets.clone(), dir.join("job-logs"));
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    let transport = McpHttpTransport::new(registry.clone(), inventory.clone());
    let mut page_chat = PageChatManager::new(
        inventory.clone(),
        registry.clone(),
        jobs.clone(),
        transport,
        "127.0.0.1:7480".parse().unwrap(),
        dir.to_path_buf(),
    );
    if let Some(path) = cli_search_path {
        page_chat = page_chat.with_cli_search_path(path);
    }
    #[cfg(target_os = "linux")]
    {
        page_chat = page_chat.with_sandbox_launcher(install_fake_sandbox(dir));
    }
    let app = remotease_web::router(
        AppState::new(registry, jobs, TOKEN.to_string()).with_page_chat(page_chat.clone()),
    );
    (app, inventory, page_chat)
}

#[cfg(target_os = "linux")]
fn install_fake_sandbox(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let launcher = dir.join("test-sandbox-launcher");
    std::fs::write(
        &launcher,
        "#!/bin/sh\n\
         while [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\n\
         [ \"$#\" -gt 0 ] || exit 97\n\
         shift\n\
         exec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    launcher
}

async fn get(app: &axum::Router, path: &str, authenticated: bool) -> axum::response::Response {
    let mut request = Request::builder().method("GET").uri(path);
    if authenticated {
        request = request.header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    }
    app.clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn request_json(
    app: &axum::Router,
    method: &str,
    path: &str,
    authenticated: bool,
    body: serde_json::Value,
) -> axum::response::Response {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if authenticated {
        request = request.header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    }
    app.clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

#[cfg(unix)]
fn install_fake_claude(bin: &Path, calls: &Path, model_body: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(bin).unwrap();
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = auth ] && [ \"$2\" = status ]; then\n\
           printf '%s\\n' '{{\"authMethod\":\"claude.ai\"}}'\n\
           exit 0\n\
         fi\n\
         printf 'call\\n' >> '{}'\n\
         {model_body}\n",
        calls.display()
    );
    let executable = bin.join("claude");
    std::fs::write(&executable, script).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
async fn wait_until_inactive(manager: &PageChatManager, page: ChatPageKey) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !manager.load(page).await.unwrap().generation_active {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("chat generation should become inactive");
}

#[tokio::test]
async fn load_requires_bearer_and_does_not_create_a_session_or_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let (app, inventory) = app(dir.path()).await;

    assert_eq!(
        get(&app, "/api/ai-chat/marketplace", false).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let response = get(&app, "/api/ai-chat/marketplace", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let conversation: PageChatConversation = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();

    assert_eq!(conversation.page, ChatPageKey::Marketplace);
    assert!(conversation.messages.is_empty());
    assert!(!conversation.generation_active);
    assert!(
        inventory
            .page_chat()
            .get("marketplace")
            .await
            .unwrap()
            .is_none()
    );
    assert!(!dir.path().join("page-chat").exists());
}

#[tokio::test]
async fn setup_host_requires_bearer_and_reports_claude_and_ssh() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _inventory) = app(dir.path()).await;
    assert_eq!(
        get(&app, "/api/setup/host", false).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let response = get(&app, "/api/setup/host", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(body["ssh_client"].is_boolean(), "{body}");
    assert!(body["claude"]["installed"].is_boolean(), "{body}");
    assert!(body["claude"]["logged_in"].is_boolean(), "{body}");
}

#[tokio::test]
async fn load_restores_persisted_messages_without_exposing_session_or_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let (app, inventory) = app(dir.path()).await;
    let store = inventory.page_chat();
    store
        .get_or_create(
            "fleet",
            "00000000-0000-4000-8000-000000000001",
            &dir.path().join("page-chat/fleet").to_string_lossy(),
        )
        .await
        .unwrap();
    store
        .record_user("fleet", "turn-one", "Show my fleet")
        .await
        .unwrap();
    let assistant = store.begin_assistant("fleet", "turn-one").await.unwrap();
    store
        .append_assistant(assistant.id, "Two servers.")
        .await
        .unwrap();
    store
        .finish_assistant(assistant.id, AssistantMessageState::Complete)
        .await
        .unwrap();

    let response = get(&app, "/api/ai-chat/fleet", true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let conversation: PageChatConversation = serde_json::from_value(body.clone()).unwrap();

    assert_eq!(conversation.page, ChatPageKey::Fleet);
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(conversation.messages[0].content, "Show my fleet");
    assert_eq!(conversation.messages[1].content, "Two servers.");
    assert_eq!(
        conversation.messages[1].state,
        AssistantMessageState::Complete
    );
    assert!(body.get("workspace").is_none());
    assert!(body.get("claude_session_id").is_none());
}

#[tokio::test]
async fn load_rejects_unknown_page_keys_before_touching_chat_storage() {
    let dir = tempfile::tempdir().unwrap();
    let (app, inventory) = app(dir.path()).await;

    let response = get(&app, "/api/ai-chat/not-a-page", true).await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        inventory
            .page_chat()
            .get("not-a-page")
            .await
            .unwrap()
            .is_none()
    );
    assert!(!dir.path().join("page-chat").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn turns_validate_messages_and_stream_ordered_json_events() {
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("calls");
    let bin = dir.path().join("bin");
    install_fake_claude(
        &bin,
        &calls,
        r#"printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"first"}}}'
           printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"second"}}}'
           exit 0"#,
    );
    let (app, inventory, _manager) =
        app_with_cli(dir.path(), Some(bin.as_os_str().to_owned())).await;

    for (turn_id, content) in [
        ("blank", " \n\t ".to_string()),
        ("oversized", "x".repeat(16_001)),
    ] {
        let response = request_json(
            &app,
            "POST",
            "/api/ai-chat/fleet/messages",
            true,
            serde_json::json!({"turn_id": turn_id, "content": content}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(inventory.page_chat().get("fleet").await.unwrap().is_none());

    let response = request_json(
        &app,
        "POST",
        "/api/ai-chat/fleet/messages",
        true,
        serde_json::json!({"turn_id": "turn-one", "content": "List fleet"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let events = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|json| serde_json::from_str::<serde_json::Value>(json).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["delta", "delta", "done"]
    );
    assert_eq!(events[0]["text"], "first");
    assert_eq!(events[1]["text"], "second");
    assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn turns_duplicate_send_and_retry_preserve_one_user_message() {
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("calls");
    let bin = dir.path().join("bin");
    install_fake_claude(
        &bin,
        &calls,
        r#"printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"partial"}}}'
           exit 1"#,
    );
    let (app, inventory, _manager) =
        app_with_cli(dir.path(), Some(bin.as_os_str().to_owned())).await;
    let body = serde_json::json!({"turn_id": "turn-one", "content": "List fleet"});

    let first = request_json(
        &app,
        "POST",
        "/api/ai-chat/fleet/messages",
        true,
        body.clone(),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(first.into_body(), 1 << 20)
        .await
        .unwrap();

    let duplicate = request_json(&app, "POST", "/api/ai-chat/fleet/messages", true, body).await;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);

    let retry = request_json(
        &app,
        "POST",
        "/api/ai-chat/fleet/messages/turn-one/retry",
        true,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(retry.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(retry.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 2);
    assert_eq!(
        inventory
            .page_chat()
            .messages("fleet")
            .await
            .unwrap()
            .iter()
            .filter(|message| message.role == remotease_inventory::PageChatRole::User)
            .count(),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn turns_stop_is_scoped_to_their_page_and_sse_disconnect_does_not_stop() {
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("calls");
    let bin = dir.path().join("bin");
    install_fake_claude(
        &bin,
        &calls,
        r#"printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"working"}}}'
           exec /bin/sleep 30"#,
    );
    let (app, inventory, manager) =
        app_with_cli(dir.path(), Some(bin.as_os_str().to_owned())).await;
    let fleet = request_json(
        &app,
        "POST",
        "/api/ai-chat/fleet/messages",
        true,
        serde_json::json!({"turn_id": "fleet-turn", "content": "Work on fleet"}),
    )
    .await;
    let inventory_response = request_json(
        &app,
        "POST",
        "/api/ai-chat/inventory/messages",
        true,
        serde_json::json!({"turn_id": "inventory-turn", "content": "Work on inventory"}),
    )
    .await;
    assert_eq!(fleet.status(), StatusCode::OK);
    assert_eq!(inventory_response.status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if std::fs::read_to_string(&calls).is_ok_and(|contents| contents.lines().count() == 2) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both Claude processes should start before stopping one");

    let stopped = request_json(
        &app,
        "DELETE",
        "/api/ai-chat/fleet/generation",
        true,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(stopped.status(), StatusCode::OK);
    assert!(
        !manager
            .load(ChatPageKey::Fleet)
            .await
            .unwrap()
            .generation_active
    );
    assert!(
        manager
            .load(ChatPageKey::Inventory)
            .await
            .unwrap()
            .generation_active
    );
    // Dropping the SSE stream (the browser left the page) must NOT end the
    // answer: it keeps running until it is explicitly stopped.
    drop(inventory_response);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        manager
            .load(ChatPageKey::Inventory)
            .await
            .unwrap()
            .generation_active,
        "an SSE disconnect must leave the generation running"
    );
    let stopped_inventory = request_json(
        &app,
        "DELETE",
        "/api/ai-chat/inventory/generation",
        true,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(stopped_inventory.status(), StatusCode::OK);
    wait_until_inactive(&manager, ChatPageKey::Inventory).await;

    let fleet_messages = inventory.page_chat().messages("fleet").await.unwrap();
    let inventory_messages = inventory.page_chat().messages("inventory").await.unwrap();
    assert_eq!(
        fleet_messages.last().unwrap().state,
        AssistantMessageState::Interrupted
    );
    assert_eq!(
        inventory_messages.last().unwrap().state,
        AssistantMessageState::Interrupted
    );
    assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 2);
}

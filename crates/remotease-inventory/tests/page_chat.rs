use remotease_inventory::{
    AssistantMessageState, Inventory, PAGE_CHAT_MESSAGE_MAX_CHARS, PageChatRole,
};

async fn open() -> (tempfile::TempDir, Inventory) {
    let dir = tempfile::tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    (dir, inventory)
}

#[tokio::test]
async fn get_or_create_preserves_the_first_session_mapping() {
    let (_dir, inventory) = open().await;
    let store = inventory.page_chat();

    let first = store
        .get_or_create("inventory", "session-one", "/data/chat/inventory")
        .await
        .unwrap();
    let repeated = store
        .get_or_create("inventory", "session-two", "/data/chat/other")
        .await
        .unwrap();
    let fetched = store.get("inventory").await.unwrap().unwrap();

    assert_eq!(first.claude_session_id, "session-one");
    assert_eq!(first.workspace, "/data/chat/inventory");
    assert_eq!(repeated, first);
    assert_eq!(fetched, first);
}

#[tokio::test]
async fn session_context_readiness_can_be_updated() {
    let (_dir, inventory) = open().await;
    let store = inventory.page_chat();
    let session = store
        .get_or_create("fleet", "session-one", "/data/page-chat/fleet")
        .await
        .unwrap();
    assert!(!session.context_initialized);

    store
        .update_session("fleet", "session-two", "/restored/page-chat/fleet", false)
        .await
        .unwrap();
    store.mark_context_initialized("fleet").await.unwrap();

    let updated = store.get("fleet").await.unwrap().unwrap();
    assert_eq!(updated.claude_session_id, "session-two");
    assert_eq!(updated.workspace, "/restored/page-chat/fleet");
    assert!(updated.context_initialized);
}

#[tokio::test]
async fn interrupt_streaming_marks_only_page_streams_as_interrupted() {
    let (_dir, inventory) = open().await;
    let store = inventory.page_chat();
    store
        .get_or_create("fleet", "fleet-session", "/chat/fleet")
        .await
        .unwrap();
    store
        .get_or_create("inventory", "inventory-session", "/chat/inventory")
        .await
        .unwrap();
    store
        .record_user("fleet", "fleet-complete", "Completed turn")
        .await
        .unwrap();
    store
        .record_user("fleet", "fleet-turn", "List fleet")
        .await
        .unwrap();
    store
        .record_user("inventory", "inventory-turn", "List stock")
        .await
        .unwrap();
    let fleet_complete = store
        .begin_assistant("fleet", "fleet-complete")
        .await
        .unwrap();
    store
        .finish_assistant(fleet_complete.id, AssistantMessageState::Complete)
        .await
        .unwrap();
    let _fleet_stream = store.begin_assistant("fleet", "fleet-turn").await.unwrap();
    let inventory_stream = store
        .begin_assistant("inventory", "inventory-turn")
        .await
        .unwrap();
    assert_eq!(store.interrupt_streaming("fleet").await.unwrap(), 1);

    let fleet_messages = store.messages("fleet").await.unwrap();
    let inventory_messages = store.messages("inventory").await.unwrap();
    assert_eq!(
        fleet_messages
            .iter()
            .find(|message| message.turn_id == "fleet-turn"
                && message.role == PageChatRole::Assistant)
            .unwrap()
            .state,
        AssistantMessageState::Interrupted
    );
    assert_eq!(
        fleet_messages
            .iter()
            .find(|message| message.turn_id == "fleet-complete"
                && message.role == PageChatRole::Assistant)
            .unwrap()
            .state,
        AssistantMessageState::Complete
    );
    assert_eq!(
        inventory_messages[1].state,
        AssistantMessageState::Streaming
    );
    assert_eq!(inventory_stream.state, AssistantMessageState::Streaming);
}

#[tokio::test]
async fn page_mappings_are_isolated() {
    let (_dir, inventory) = open().await;
    let store = inventory.page_chat();

    let inventory_page = store
        .get_or_create("inventory", "inventory-session", "/chat/inventory")
        .await
        .unwrap();
    let fleet_page = store
        .get_or_create("fleet", "fleet-session", "/chat/fleet")
        .await
        .unwrap();

    assert_ne!(
        inventory_page.claude_session_id,
        fleet_page.claude_session_id
    );
    assert_ne!(inventory_page.workspace, fleet_page.workspace);
    assert_eq!(
        store
            .get("inventory")
            .await
            .unwrap()
            .unwrap()
            .claude_session_id,
        "inventory-session"
    );
    assert_eq!(
        store.get("fleet").await.unwrap().unwrap().claude_session_id,
        "fleet-session"
    );
}

#[tokio::test]
async fn concurrent_first_creation_returns_one_winning_mapping() {
    let (_dir, inventory) = open().await;
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(12));
    let mut tasks = Vec::new();

    for index in 0..12 {
        let inventory = inventory.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            inventory
                .page_chat()
                .get_or_create(
                    "fleet",
                    &format!("session-{index}"),
                    &format!("/chat/fleet/{index}"),
                )
                .await
                .unwrap()
        }));
    }

    let mut mappings = Vec::new();
    for task in tasks {
        mappings.push(task.await.unwrap());
    }

    assert!(mappings.iter().all(|mapping| mapping == &mappings[0]));
    assert_eq!(
        inventory.page_chat().get("fleet").await.unwrap().unwrap(),
        mappings[0]
    );
}

#[tokio::test]
async fn messages_are_ordered_and_assistant_chunks_finish_with_status() {
    let (_dir, inventory) = open().await;
    let store = inventory.page_chat();
    store
        .get_or_create("inventory", "session-one", "/chat/inventory")
        .await
        .unwrap();

    let (user, inserted) = store
        .record_user("inventory", "turn-one", "Show current stock")
        .await
        .unwrap();
    assert!(inserted);
    assert_eq!(user.role, PageChatRole::User);
    assert_eq!(user.content, "Show current stock");

    let assistant = store
        .begin_assistant("inventory", "turn-one")
        .await
        .unwrap();
    store
        .append_assistant(assistant.id, "There are ")
        .await
        .unwrap();
    store
        .append_assistant(assistant.id, "12 items.")
        .await
        .unwrap();
    store
        .finish_assistant(assistant.id, AssistantMessageState::Complete)
        .await
        .unwrap();

    let messages = store.messages("inventory").await.unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0], user);
    assert_eq!(messages[1].role, PageChatRole::Assistant);
    assert_eq!(messages[1].content, "There are 12 items.");
    assert_eq!(messages[1].state, AssistantMessageState::Complete);
    assert!(messages[0].id < messages[1].id);
}

#[tokio::test]
async fn repeated_user_turn_is_idempotent_and_rejects_changed_content() {
    let (_dir, inventory) = open().await;
    let store = inventory.page_chat();
    store
        .get_or_create("fleet", "fleet-session", "/chat/fleet")
        .await
        .unwrap();

    let (first, first_inserted) = store
        .record_user("fleet", "turn-1", "List fleet")
        .await
        .unwrap();
    let (duplicate, duplicate_inserted) = store
        .record_user("fleet", "turn-1", "List fleet")
        .await
        .unwrap();

    assert!(first_inserted);
    assert!(!duplicate_inserted);
    assert_eq!(duplicate, first);
    assert!(
        store
            .record_user("fleet", "turn-1", "Delete fleet")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn retry_adds_a_new_assistant_attempt_without_duplicating_user_turn() {
    let (_dir, inventory) = open().await;
    let store = inventory.page_chat();
    store
        .get_or_create("fleet", "fleet-session", "/chat/fleet")
        .await
        .unwrap();
    store
        .record_user("fleet", "turn-1", "List fleet")
        .await
        .unwrap();

    let first = store.begin_assistant("fleet", "turn-1").await.unwrap();
    store.append_assistant(first.id, "partial").await.unwrap();
    store
        .finish_assistant(first.id, AssistantMessageState::Interrupted)
        .await
        .unwrap();

    let retry = store.begin_assistant("fleet", "turn-1").await.unwrap();
    store.append_assistant(retry.id, "complete").await.unwrap();
    store
        .finish_assistant(retry.id, AssistantMessageState::Complete)
        .await
        .unwrap();

    let messages = store.messages("fleet").await.unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.role == PageChatRole::User)
            .count(),
        1
    );
    let attempts = messages
        .iter()
        .filter(|message| message.role == PageChatRole::Assistant)
        .collect::<Vec<_>>();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].attempt, 1);
    assert_eq!(attempts[0].state, AssistantMessageState::Interrupted);
    assert_eq!(attempts[1].attempt, 2);
    assert_eq!(attempts[1].state, AssistantMessageState::Complete);
}

#[tokio::test]
async fn user_message_size_is_bounded() {
    let (_dir, inventory) = open().await;
    let store = inventory.page_chat();
    store
        .get_or_create("inventory", "session-one", "/chat/inventory")
        .await
        .unwrap();

    assert!(
        store
            .record_user(
                "inventory",
                "turn-too-long",
                &"x".repeat(PAGE_CHAT_MESSAGE_MAX_CHARS + 1),
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn user_message_requires_an_existing_page_session() {
    let (_dir, inventory) = open().await;
    let store = inventory.page_chat();
    store
        .get_or_create("inventory", "session-one", "/chat/inventory")
        .await
        .unwrap();
    store
        .record_user("inventory", "turn-one", "Hello")
        .await
        .unwrap();

    assert!(
        store
            .record_user("unknown-page", "turn-two", "Hello")
            .await
            .is_err()
    );
    assert!(store.messages("unknown-page").await.unwrap().is_empty());
}

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use remotease_shell::chat::{ChatError, ChatEvent, ChatPageKey};
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;

use crate::AppState;

#[derive(Deserialize)]
pub struct SendMessageBody {
    turn_id: String,
    content: String,
}

pub async fn load(State(state): State<AppState>, Path(page): Path<String>) -> Response {
    let Some(page) = ChatPageKey::parse(&page) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "code": "invalid_input",
                "message": "unsupported chat page"
            })),
        )
            .into_response();
    };
    let Some(manager) = &state.page_chat else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "code": "unavailable",
                "message": "page chat is not configured"
            })),
        )
            .into_response();
    };

    match manager.load(page).await {
        Ok(conversation) => Json(conversation).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "code": "internal",
                "message": "could not load page chat"
            })),
        )
            .into_response(),
    }
}

pub async fn send(
    State(state): State<AppState>,
    Path(page): Path<String>,
    Json(body): Json<SendMessageBody>,
) -> Response {
    let Some(page) = ChatPageKey::parse(&page) else {
        return invalid_page();
    };
    let Some(manager) = &state.page_chat else {
        return unavailable();
    };
    match manager.send(page, body.turn_id, body.content).await {
        Ok(receiver) => stream_events(receiver),
        Err(error) => chat_error(error),
    }
}

pub async fn retry(
    State(state): State<AppState>,
    Path((page, turn_id)): Path<(String, String)>,
) -> Response {
    let Some(page) = ChatPageKey::parse(&page) else {
        return invalid_page();
    };
    let Some(manager) = &state.page_chat else {
        return unavailable();
    };
    match manager.retry(page, turn_id).await {
        Ok(receiver) => stream_events(receiver),
        Err(error) => chat_error(error),
    }
}

pub async fn stop(State(state): State<AppState>, Path(page): Path<String>) -> Response {
    let Some(page) = ChatPageKey::parse(&page) else {
        return invalid_page();
    };
    let Some(manager) = &state.page_chat else {
        return unavailable();
    };
    match manager.stop(page).await {
        Ok(stopped) => Json(json!({"stopped": stopped})).into_response(),
        Err(error) => chat_error(error),
    }
}

fn stream_events(receiver: tokio::sync::mpsc::Receiver<ChatEvent>) -> Response {
    let events = stream::unfold(receiver, |mut receiver| async move {
        let event = receiver.recv().await?;
        let data = serde_json::to_string(&event).ok()?;
        Some((
            Ok::<Event, Infallible>(Event::default().data(data)),
            receiver,
        ))
    });
    Sse::new(events).into_response()
}

fn invalid_page() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "code": "invalid_input",
            "message": "unsupported chat page"
        })),
    )
        .into_response()
}

fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "code": "unavailable",
            "message": "page chat is not configured"
        })),
    )
        .into_response()
}

fn chat_error(error: ChatError) -> Response {
    let (status, code, message) = match error {
        ChatError::InvalidMessage | ChatError::InvalidTurnId => (
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "the chat message or turn id is invalid",
        ),
        ChatError::Busy | ChatError::DuplicateTurn | ChatError::NotRetryable => (
            StatusCode::CONFLICT,
            "conflict",
            "the chat turn cannot be started in its current state",
        ),
        ChatError::CliNotInstalled | ChatError::SubscriptionRequired | ChatError::AuthStatus(_) => {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "claude_unavailable",
                "Claude Code needs an active Claude.ai subscription login",
            )
        }
        ChatError::Stopped => (
            StatusCode::CONFLICT,
            "stopped",
            "the chat generation was stopped",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "could not run this chat turn",
        ),
    };
    (status, Json(json!({"code": code, "message": message}))).into_response()
}

/// `GET /api/setup/host` — what this computer has for the things Remotease
/// leans on, so the first-run check can say what is missing.
pub async fn setup_host(State(state): State<AppState>) -> Response {
    let claude = match &state.page_chat {
        Some(manager) => manager.claude_status().await,
        None => remotease_shell::chat::ClaudeStatus {
            installed: false,
            logged_in: false,
        },
    };
    let ssh_client = tokio::task::spawn_blocking(|| {
        std::env::var_os("PATH").is_some_and(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let exe = dir.join(if cfg!(windows) { "ssh.exe" } else { "ssh" });
                exe.is_file()
            })
        })
    })
    .await
    .unwrap_or(false);
    Json(json!({
        "ssh_client": ssh_client,
        "claude": { "installed": claude.installed, "logged_in": claude.logged_in },
        "plugins_dir": state.plugins_dir.as_ref().map(|p| p.display().to_string()),
    }))
    .into_response()
}

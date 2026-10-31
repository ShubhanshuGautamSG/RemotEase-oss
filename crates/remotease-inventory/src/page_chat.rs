use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};

use crate::{Inventory, InventoryError, Result};

pub const PAGE_CHAT_MESSAGE_MAX_CHARS: usize = 16_000;
const PAGE_CHAT_ASSISTANT_MAX_CHARS: usize = 64_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PageChatRole {
    User,
    Assistant,
}

impl PageChatRole {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "user" => Ok(Self::User),
            "assistant" => Ok(Self::Assistant),
            other => Err(InventoryError::Corrupt(format!(
                "unknown page chat role: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssistantMessageState {
    Streaming,
    Complete,
    Interrupted,
    Failed,
}

impl AssistantMessageState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Complete => "complete",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "streaming" => Ok(Self::Streaming),
            "complete" => Ok(Self::Complete),
            "interrupted" => Ok(Self::Interrupted),
            "failed" => Ok(Self::Failed),
            other => Err(InventoryError::Corrupt(format!(
                "unknown page chat message state: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageChatSession {
    pub page_key: String,
    pub claude_session_id: String,
    pub workspace: String,
    pub context_initialized: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageChatMessage {
    pub id: i64,
    pub page_key: String,
    pub turn_id: String,
    pub role: PageChatRole,
    pub attempt: u32,
    pub content: String,
    pub state: AssistantMessageState,
    pub created_at: i64,
    pub updated_at: i64,
}

fn message_from_row(row: &SqliteRow) -> Result<PageChatMessage> {
    let attempt: i64 = row.try_get("attempt")?;
    Ok(PageChatMessage {
        id: row.try_get("id")?,
        page_key: row.try_get("page_key")?,
        turn_id: row.try_get("turn_id")?,
        role: PageChatRole::parse(row.try_get("role")?)?,
        attempt: u32::try_from(attempt)
            .map_err(|_| InventoryError::Corrupt(format!("invalid chat attempt: {attempt}")))?,
        content: row.try_get("content")?,
        state: AssistantMessageState::parse(row.try_get("state")?)?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

#[derive(Clone)]
pub struct PageChatStore {
    pool: SqlitePool,
}

impl PageChatStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Return the existing page mapping or atomically create its first one.
    pub async fn get_or_create(
        &self,
        page_key: &str,
        claude_session_id: &str,
        workspace: &str,
    ) -> Result<PageChatSession> {
        let timestamp = now();
        sqlx::query(
            "INSERT INTO page_chat_sessions
               (page_key, claude_session_id, workspace, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(page_key) DO NOTHING",
        )
        .bind(page_key)
        .bind(claude_session_id)
        .bind(workspace)
        .bind(timestamp)
        .bind(timestamp)
        .execute(&self.pool)
        .await?;

        Ok(self
            .get(page_key)
            .await?
            .expect("page mapping was inserted or already existed"))
    }

    pub async fn get(&self, page_key: &str) -> Result<Option<PageChatSession>> {
        let row = sqlx::query(
            "SELECT page_key, claude_session_id, workspace, context_initialized,
                    created_at, updated_at
             FROM page_chat_sessions WHERE page_key = ?",
        )
        .bind(page_key)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| PageChatSession {
            page_key: row.get("page_key"),
            claude_session_id: row.get("claude_session_id"),
            workspace: row.get("workspace"),
            context_initialized: row.get::<i64, _>("context_initialized") != 0,
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        }))
    }

    pub async fn update_session(
        &self,
        page_key: &str,
        claude_session_id: &str,
        workspace: &str,
        context_initialized: bool,
    ) -> Result<()> {
        let updated = sqlx::query(
            "UPDATE page_chat_sessions
             SET claude_session_id = ?, workspace = ?, context_initialized = ?,
                 updated_at = ?
             WHERE page_key = ?",
        )
        .bind(claude_session_id)
        .bind(workspace)
        .bind(i64::from(context_initialized))
        .bind(now())
        .bind(page_key)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(InventoryError::InvalidEntry(
                "page chat session does not exist".into(),
            ));
        }
        Ok(())
    }

    pub async fn mark_context_initialized(&self, page_key: &str) -> Result<()> {
        let updated = sqlx::query(
            "UPDATE page_chat_sessions
             SET context_initialized = 1, updated_at = ?
             WHERE page_key = ?",
        )
        .bind(now())
        .bind(page_key)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(InventoryError::InvalidEntry(
                "page chat session does not exist".into(),
            ));
        }
        Ok(())
    }

    pub async fn interrupt_streaming(&self, page_key: &str) -> Result<u64> {
        let updated = sqlx::query(
            "UPDATE page_chat_messages
             SET state = 'interrupted', updated_at = ?
             WHERE page_key = ? AND role = 'assistant' AND state = 'streaming'",
        )
        .bind(now())
        .bind(page_key)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(updated)
    }

    pub async fn messages(&self, page_key: &str) -> Result<Vec<PageChatMessage>> {
        let rows = sqlx::query(
            "SELECT id, page_key, turn_id, role, attempt, content, state, created_at, updated_at
             FROM page_chat_messages WHERE page_key = ? ORDER BY id",
        )
        .bind(page_key)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(message_from_row).collect()
    }

    pub async fn record_user(
        &self,
        page_key: &str,
        turn_id: &str,
        content: &str,
    ) -> Result<(PageChatMessage, bool)> {
        validate_content(content, PAGE_CHAT_MESSAGE_MAX_CHARS)?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing = sqlx::query(
            "SELECT id, page_key, turn_id, role, attempt, content, state, created_at, updated_at
             FROM page_chat_messages WHERE page_key = ? AND turn_id = ?
               AND role = 'user' AND attempt = 0",
        )
        .bind(page_key)
        .bind(turn_id)
        .fetch_optional(&mut *tx)
        .await?;

        if let Some(row) = existing {
            let message = message_from_row(&row)?;
            if message.content != content {
                return Err(InventoryError::InvalidEntry(
                    "turn id was already used with different content".into(),
                ));
            }
            tx.commit().await?;
            return Ok((message, false));
        }

        let timestamp = now();
        let inserted = sqlx::query(
            "INSERT INTO page_chat_messages
               (page_key, turn_id, role, attempt, content, state, created_at, updated_at)
             SELECT ?, ?, 'user', 0, ?, 'complete', ?, ?
             WHERE EXISTS (SELECT 1 FROM page_chat_sessions WHERE page_key = ?)",
        )
        .bind(page_key)
        .bind(turn_id)
        .bind(content)
        .bind(timestamp)
        .bind(timestamp)
        .bind(page_key)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 0 {
            return Err(InventoryError::InvalidEntry(
                "page chat session does not exist".into(),
            ));
        }
        let id = inserted.last_insert_rowid();
        let row = sqlx::query(
            "SELECT id, page_key, turn_id, role, attempt, content, state, created_at, updated_at
             FROM page_chat_messages WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let message = message_from_row(&row)?;
        tx.commit().await?;
        Ok((message, true))
    }

    pub async fn begin_assistant(&self, page_key: &str, turn_id: &str) -> Result<PageChatMessage> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let has_user = sqlx::query(
            "SELECT 1 FROM page_chat_messages
             WHERE page_key = ? AND turn_id = ? AND role = 'user' AND attempt = 0",
        )
        .bind(page_key)
        .bind(turn_id)
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        if !has_user {
            return Err(InventoryError::InvalidEntry(
                "user turn does not exist".into(),
            ));
        }

        let previous = sqlx::query(
            "SELECT attempt, state FROM page_chat_messages
             WHERE page_key = ? AND turn_id = ? AND role = 'assistant'
             ORDER BY attempt DESC LIMIT 1",
        )
        .bind(page_key)
        .bind(turn_id)
        .fetch_optional(&mut *tx)
        .await?;
        let attempt = match previous {
            Some(row) => {
                let state: String = row.try_get("state")?;
                if state == "streaming" {
                    return Err(InventoryError::InvalidEntry(
                        "assistant turn is already streaming".into(),
                    ));
                }
                row.try_get::<i64, _>("attempt")?
                    .checked_add(1)
                    .ok_or_else(|| InventoryError::InvalidEntry("too many retries".into()))?
            }
            None => 1,
        };
        let timestamp = now();
        let id = sqlx::query(
            "INSERT INTO page_chat_messages
               (page_key, turn_id, role, attempt, content, state, created_at, updated_at)
             VALUES (?, ?, 'assistant', ?, '', 'streaming', ?, ?)",
        )
        .bind(page_key)
        .bind(turn_id)
        .bind(attempt)
        .bind(timestamp)
        .bind(timestamp)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        let row = sqlx::query(
            "SELECT id, page_key, turn_id, role, attempt, content, state, created_at, updated_at
             FROM page_chat_messages WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let message = message_from_row(&row)?;
        tx.commit().await?;
        Ok(message)
    }

    pub async fn append_assistant(&self, message_id: i64, chunk: &str) -> Result<()> {
        let timestamp = now();
        let updated = sqlx::query(
            "UPDATE page_chat_messages
             SET content = content || ?, updated_at = ?
             WHERE id = ? AND role = 'assistant' AND state = 'streaming'
               AND length(content) + length(?) <= ?",
        )
        .bind(chunk)
        .bind(timestamp)
        .bind(message_id)
        .bind(chunk)
        .bind(PAGE_CHAT_ASSISTANT_MAX_CHARS as i64)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(InventoryError::InvalidEntry(
                "assistant message is not streaming or exceeds its size limit".into(),
            ));
        }
        Ok(())
    }

    pub async fn finish_assistant(
        &self,
        message_id: i64,
        state: AssistantMessageState,
    ) -> Result<()> {
        if state == AssistantMessageState::Streaming {
            return Err(InventoryError::InvalidEntry(
                "assistant message must finish in a terminal state".into(),
            ));
        }
        let updated = sqlx::query(
            "UPDATE page_chat_messages SET state = ?, updated_at = ?
             WHERE id = ? AND role = 'assistant' AND state = 'streaming'",
        )
        .bind(state.as_str())
        .bind(now())
        .bind(message_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if updated == 0 {
            return Err(InventoryError::InvalidEntry(
                "assistant message is not streaming".into(),
            ));
        }
        Ok(())
    }
}

impl Inventory {
    pub fn page_chat(&self) -> PageChatStore {
        PageChatStore::new(self.pool().clone())
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn validate_content(content: &str, max_chars: usize) -> Result<()> {
    if content.trim().is_empty() {
        return Err(InventoryError::InvalidEntry(
            "message content must not be empty".into(),
        ));
    }
    if content.chars().count() > max_chars {
        return Err(InventoryError::InvalidEntry(format!(
            "message exceeds {max_chars} characters"
        )));
    }
    Ok(())
}

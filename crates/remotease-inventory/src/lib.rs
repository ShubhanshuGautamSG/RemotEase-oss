//! SQLite-backed inventory store for the Remotease platform.
//!
//! One SQLite file holds every platform table (spec §6): `vps`, `jobs`,
//! `audit`, `app_kv`, `secrets_meta`, plus the marketplace tables
//! `provider_links` and `market_plans`. This crate owns the schema and the
//! VPS CRUD plus the app-scoped key/value store; sibling crates
//! (`remotease-jobs`, `remotease-registry`) read and write their own tables
//! on the same pool.
//!
//! Secret material never appears here: `key_ref`/`password_ref`/`token_ref`
//! hold opaque [`SecretRef`] strings only.

/// Build a query string from compile-time constants (column lists) only; never
/// from user input. sqlx 0.9 requires dynamic SQL to be explicitly vouched for.
macro_rules! sql {
    ($($t:tt)*) => {
        ::sqlx::AssertSqlSafe(format!($($t)*))
    };
}

mod activity;
mod backlog;
mod kv;
mod page_chat;
mod passkeys;
mod plugin_consents;
mod providers;
mod publishers;
mod shell_history;
mod vps;
mod vps_user_credentials;

use std::path::Path;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

pub use activity::{ActivityNote, ActivityStore, AuditCall, NOTES_KEEP};
pub use backlog::{BACKLOG_MAX_ROWS, BacklogEntry, BacklogStatus, BacklogStore, NewBacklogEntry};
pub use kv::AppKv;
pub use page_chat::{
    AssistantMessageState, PAGE_CHAT_MESSAGE_MAX_CHARS, PageChatMessage, PageChatRole,
    PageChatSession, PageChatStore,
};
pub use passkeys::{Passkey, PasskeyStore};
pub use plugin_consents::{PluginConsent, PluginConsentStore, sha256_hex, wasm_sha256};
pub use providers::{MarketPlanSource, ProviderLinkRow, ProviderPlanRow, ProviderTokenCheck};
pub use publishers::{Publisher, PublisherStore, validate_publisher_name};
pub use shell_history::{
    NewShellHistory, SHELL_HISTORY_MAX_ROWS, ShellHistoryEntry, ShellHistoryStore,
};
pub use vps::{InventoryError, NewVps, Vps, VpsStatus};
pub use vps_user_credentials::VpsUserCredential;

pub type Result<T> = std::result::Result<T, InventoryError>;

/// The single allowlist every `ssh`-argv `user@host` interpolation runs
/// through — shared by `ssh.forward` and remote-shell spawn so the rule
/// can't drift between call sites. Rejects values `ssh` would read as
/// another option (`-oProxyCommand=…` runs a command) plus whitespace
/// and shell metacharacters.
pub fn ssh_user_is_safe(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 64
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && user
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Handle to the platform database. Cheap to clone (the pool is an `Arc`).
#[derive(Clone)]
pub struct Inventory {
    pool: SqlitePool,
}

impl Inventory {
    /// Open (or create) the database at `path` and run pending migrations.
    /// Idempotent: reopening an existing database is a no-op for the schema.
    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(InventoryError::Io)?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .connect_with(options)
            .await
            .map_err(InventoryError::Db)?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .map_err(InventoryError::Migrate)?;
        Ok(Self { pool })
    }

    /// Newest schema migration this build ships — what a restored database
    /// may not exceed.
    pub fn schema_version() -> i64 {
        sqlx::migrate!("./migrations")
            .iter()
            .map(|m| m.version)
            .max()
            .unwrap_or(0)
    }

    /// App-scoped key/value store. Keys written under `app_id` are invisible
    /// to every other app id.
    pub fn kv(&self, app_id: &str) -> AppKv {
        AppKv::new(self.pool.clone(), app_id)
    }
}

//! Opt-in, local-only telemetry (M8): the decision is no phone-home, ever
//! — a JSONL event sink under the data dir that exists only to help the
//! user attach diagnostics to a bug report. `docs/telemetry.md` is the
//! decision record.
//!
//! [`TelemetrySink::new`] takes `enabled` straight from
//! `telemetry.enabled`/`REMOTEASE_TELEMETRY` (default false). Disabled
//! means `emit` is a no-op and no `telemetry/` directory is even created.
//! Enabled appends one `{ts, kind, ...fields}` JSON object per line to
//! `<data-dir>/telemetry/events.jsonl` — the dir and file are created
//! lazily on the first event, so an enabled-but-quiet run leaves nothing
//! either.
//!
//! The contract for emitters: capability names and outcome/state codes
//! only — never input payloads, secret refs or values, IPs, hostnames,
//! actor identities, or log lines.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

/// Append-only JSONL sink for local diagnostic events.
///
/// Cheap to wrap in `Arc` and share between the registry (capability
/// errors) and the job runner (job finishes). `emit` never panics or
/// fails its caller: a write error logs once and drops the event —
/// telemetry must never change a call's outcome.
pub struct TelemetrySink {
    /// `<data-dir>/telemetry/events.jsonl`, or `None` when disabled.
    path: Option<PathBuf>,
    file: Mutex<Option<tokio::fs::File>>,
}

impl TelemetrySink {
    /// `data_dir` is the platform data dir; `enabled` is
    /// `Config::telemetry_enabled`. Disabled sinks hold no path and never
    /// touch the filesystem — not even to create `telemetry/`.
    pub fn new(data_dir: &Path, enabled: bool) -> Self {
        Self {
            path: enabled.then(|| data_dir.join("telemetry").join("events.jsonl")),
            file: Mutex::new(None),
        }
    }

    pub fn enabled(&self) -> bool {
        self.path.is_some()
    }

    /// Append `{ts, kind, ...fields}` as one JSONL line. `fields` must be
    /// a JSON object of flat, non-sensitive values (see module docs for
    /// the never-list); non-object fields are dropped to `{ts, kind}`.
    pub async fn emit(&self, kind: &str, fields: Value) {
        let Some(path) = &self.path else { return };
        // Fields go in first so the stamped envelope always wins: a
        // caller-supplied `ts` or `kind` is overwritten, never spoofed.
        let mut event = match fields {
            Value::Object(fields) => fields,
            _ => serde_json::Map::new(),
        };
        event.insert("ts".to_string(), Value::from(now_unix()));
        event.insert("kind".to_string(), Value::from(kind));
        let Ok(line) = serde_json::to_string(&event) else {
            return;
        };
        if let Err(e) = self.append(path, &line).await {
            tracing::warn!("telemetry event dropped — {e}");
        }
    }

    async fn append(&self, path: &Path, line: &str) -> std::io::Result<()> {
        let mut guard = self.file.lock().await;
        let file = if let Some(file) = guard.as_mut() {
            file
        } else {
            if let Some(dir) = path.parent() {
                tokio::fs::create_dir_all(dir).await?;
            }
            let mut opts = tokio::fs::OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                opts.mode(0o600);
            }
            guard.insert(opts.open(path).await?)
        };
        file.write_all(line.as_bytes()).await?;
        file.write_all(b"\n").await?;
        // Readers (bug-report attachments) may tail the file while the
        // process runs — flush per event, they're rare.
        file.flush().await
    }
}

#[async_trait]
impl remotease_registry::Telemetry for TelemetrySink {
    async fn emit(&self, kind: &str, fields: Value) {
        TelemetrySink::emit(self, kind, fields).await;
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

//! `audit.note` / `audit.list` — the readable activity log.
//!
//! The operator agent calls `audit.note` when it finishes a task: one
//! short summary plus the job ids it submitted. `audit.list` is
//! `human_only` and feeds the Activity page: notes next to the raw,
//! hash-only `audit` rows.

use async_trait::async_trait;
use remotease_inventory::InventoryError;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::backlog::looks_secret;

const LIST_DEFAULT: i64 = 100;
const LIST_MAX: i64 = 500;

fn map_err(e: InventoryError) -> CapabilityError {
    match e {
        InventoryError::InvalidEntry(m) => CapabilityError::InvalidInput(m),
        other => CapabilityError::Internal(other.to_string()),
    }
}

/// `audit.note` — the agent's plain-English record of a finished task.
pub struct AuditNoteCapability;

#[async_trait]
impl Capability for AuditNoteCapability {
    fn name(&self) -> &'static str {
        "audit.note"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "description": "Call once when you finish a task: one or two plain sentences on what you did for the user, and the job ids you started.",
                "properties": {
                    "summary": { "type": "string", "description": "What was done, in plain English (max 1000 chars)" },
                    "job_ids": { "type": "array", "items": { "type": "integer" } },
                    "outcome": { "type": "string", "enum": ["done", "partial", "blocked"] }
                },
                "required": ["summary", "outcome"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "job_ids": { "type": "array", "items": { "type": "integer" } }
                },
                "required": ["id", "job_ids"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let summary = input["summary"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("summary must be a string".into()))?;
        if looks_secret(summary) {
            return Err(CapabilityError::InvalidInput(
                "summary looks like it contains a secret or secret ref — describe the work without it"
                    .into(),
            ));
        }
        let outcome = input["outcome"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("outcome must be a string".into()))?;
        let job_ids: Vec<i64> = input["job_ids"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let note = ctx
            .inventory
            .activity()
            .add_note(&ctx.actor.to_string(), summary, &job_ids, outcome)
            .await
            .map_err(map_err)?;
        Ok(json!({ "id": note.id, "job_ids": note.job_ids }))
    }
}

/// `audit.list` — notes and capability calls for the Activity page.
pub struct AuditListCapability;

#[async_trait]
impl Capability for AuditListCapability {
    fn name(&self) -> &'static str {
        "audit.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": LIST_MAX },
                    "actor": { "type": "string", "description": "`human` or `agent:<session>`" }
                },
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "notes": { "type": "array", "items": { "type": "object" } },
                    "calls": { "type": "array", "items": { "type": "object" } }
                },
                "required": ["notes", "calls"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            human_only: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let limit = input["limit"]
            .as_i64()
            .unwrap_or(LIST_DEFAULT)
            .clamp(1, LIST_MAX);
        let actor = input["actor"].as_str();
        let store = ctx.inventory.activity();
        let notes = store.notes(limit, actor).await.map_err(map_err)?;
        let calls = store
            .calls(limit, actor, self.name())
            .await
            .map_err(map_err)?;
        Ok(json!({ "notes": notes, "calls": calls }))
    }
}

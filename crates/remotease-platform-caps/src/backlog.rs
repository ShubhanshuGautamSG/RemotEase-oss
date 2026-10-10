//! `backlog.*` — where an operator agent records "Remotease can't do this
//! yet" so the user can export it to the dev team.
//!
//! `suggest` and `list` are open to agents; `update` and `export` are
//! `human_only` — an agent may raise ideas but never curate or ship them.
//! All agent text is untrusted: the store sanitises and bounds it, and
//! this layer additionally refuses anything that looks like a secret.

use async_trait::async_trait;
use remotease_inventory::{BacklogEntry, BacklogStatus, InventoryError, NewBacklogEntry};
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema,
};
use serde_json::{Value, json};

fn map_err(e: InventoryError) -> CapabilityError {
    match e {
        InventoryError::InvalidEntry(m) => CapabilityError::InvalidInput(m),
        other => CapabilityError::Internal(other.to_string()),
    }
}

/// True when `s` carries something that must never be stored in a
/// shareable backlog: an opaque secret ref (`kind:ULID`), a PEM block or a
/// well-known API-token prefix.
pub(crate) fn looks_secret(s: &str) -> bool {
    if s.contains("-----BEGIN") {
        return true;
    }
    s.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '(' | ')'))
        .any(|w| {
            if let Some((kind, id)) = w.split_once(':')
                && !kind.is_empty()
                && kind.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                && id.len() == 26
                && id.chars().all(|c| c.is_ascii_alphanumeric())
                && id.chars().any(|c| c.is_ascii_digit())
            {
                return true;
            }
            ["sk-", "ghp_", "github_pat_", "xoxb-", "xoxp-", "AKIA"]
                .iter()
                .any(|p| w.starts_with(p) && w.len() >= p.len() + 12)
        })
}

fn reject_secrets(fields: &[(&str, &str)]) -> Result<(), CapabilityError> {
    for (name, v) in fields {
        if looks_secret(v) {
            return Err(CapabilityError::InvalidInput(format!(
                "{name} looks like it contains a secret or secret ref — describe the need without it"
            )));
        }
    }
    Ok(())
}

fn entry_json(e: &BacklogEntry) -> Value {
    serde_json::to_value(e).unwrap_or(Value::Null)
}

fn str_field<'a>(input: &'a Value, key: &str) -> Result<&'a str, CapabilityError> {
    input[key]
        .as_str()
        .ok_or_else(|| CapabilityError::InvalidInput(format!("{key} must be a string")))
}

fn status_filter(input: &Value) -> Result<Option<BacklogStatus>, CapabilityError> {
    match input.get("status").and_then(Value::as_str) {
        None => Ok(None),
        Some(s) => BacklogStatus::parse(s).map(Some).map_err(map_err),
    }
}

fn session_of(actor: &Actor) -> String {
    match actor {
        Actor::Human => "human".to_string(),
        Actor::Agent(id) => id.clone(),
    }
}

fn entries_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "entries": { "type": "array", "items": { "type": "object" } } },
        "required": ["entries"]
    })
}

/// `backlog.suggest` — record a missing capability.
pub struct BacklogSuggestCapability;

#[async_trait]
impl Capability for BacklogSuggestCapability {
    fn name(&self) -> &'static str {
        "backlog.suggest"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "description": "Record something the user asked for that no Remotease capability can do. Call this instead of improvising a workaround.",
                "properties": {
                    "title": { "type": "string", "description": "Short name of the missing feature (max 120 chars)" },
                    "goal": { "type": "string", "description": "What the user wanted to achieve" },
                    "why_missing": { "type": "string", "description": "Why no listed capability can do it" },
                    "tried": { "type": "array", "items": { "type": "string" }, "description": "Capability names you considered" },
                    "priority": { "type": "string", "enum": ["low", "medium", "high"] }
                },
                "required": ["title", "goal", "why_missing"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "created": { "type": "boolean" },
                    "seen": { "type": "integer" }
                },
                "required": ["id", "created", "seen"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let title = str_field(&input, "title")?;
        let goal = str_field(&input, "goal")?;
        let why = str_field(&input, "why_missing")?;
        let tried: Vec<String> = match input.get("tried") {
            None | Some(Value::Null) => Vec::new(),
            Some(v) => v
                .as_array()
                .ok_or_else(|| CapabilityError::InvalidInput("tried must be an array".into()))?
                .iter()
                .map(|t| {
                    t.as_str().map(str::to_owned).ok_or_else(|| {
                        CapabilityError::InvalidInput("tried entries must be strings".into())
                    })
                })
                .collect::<Result<_, _>>()?,
        };
        reject_secrets(&[("title", title), ("goal", goal), ("why_missing", why)])?;

        let (entry, created) = ctx
            .inventory
            .backlog()
            .suggest(&NewBacklogEntry {
                session: session_of(&ctx.actor),
                title: title.to_string(),
                goal: goal.to_string(),
                why_missing: why.to_string(),
                tried,
                priority: input["priority"].as_str().map(str::to_owned),
            })
            .await
            .map_err(map_err)?;
        Ok(json!({ "id": entry.id, "created": created, "seen": entry.seen }))
    }
}

/// `backlog.list` — read the backlog (agents check it before suggesting).
pub struct BacklogListCapability;

#[async_trait]
impl Capability for BacklogListCapability {
    fn name(&self) -> &'static str {
        "backlog.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "status": { "type": "string", "enum": ["open", "exported", "done", "wontfix"] }
                },
                "additionalProperties": false
            }),
            output: entries_schema(),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let rows = ctx
            .inventory
            .backlog()
            .list(status_filter(&input)?)
            .await
            .map_err(map_err)?;
        Ok(json!({ "entries": rows.iter().map(entry_json).collect::<Vec<_>>() }))
    }
}

/// `backlog.update` — a person triages an entry.
pub struct BacklogUpdateCapability;

#[async_trait]
impl Capability for BacklogUpdateCapability {
    fn name(&self) -> &'static str {
        "backlog.update"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "status": { "type": "string", "enum": ["open", "exported", "done", "wontfix"] },
                    "note": { "type": "string" }
                },
                "required": ["id", "status"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object", "properties": { "entry": { "type": "object" } }, "required": ["entry"] }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            human_only: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let id = input["id"]
            .as_i64()
            .ok_or_else(|| CapabilityError::InvalidInput("id must be an integer".into()))?;
        let status = BacklogStatus::parse(str_field(&input, "status")?).map_err(map_err)?;
        let entry = ctx
            .inventory
            .backlog()
            .update(id, status, input["note"].as_str())
            .await
            .map_err(map_err)?
            .ok_or_else(|| CapabilityError::NotFound(format!("backlog entry {id}")))?;
        Ok(json!({ "entry": entry_json(&entry) }))
    }
}

/// Markdown for the dev team. Titles and text are inert data: fenced
/// blockquote lines, no HTML, so nothing renders as markup downstream.
fn render_markdown(entries: &[BacklogEntry]) -> String {
    fn quote(s: &str) -> String {
        s.lines()
            .map(|l| format!("> {}", l.replace('<', "&lt;").replace('>', "&gt;")))
            .collect::<Vec<_>>()
            .join("\n")
    }
    let mut out = String::from("# Remotease feature backlog\n\n");
    out.push_str(&format!("{} suggestion(s).\n", entries.len()));
    for e in entries {
        out.push_str(&format!(
            "\n## {}. {}\n\n- priority: {}\n- requested: {}×\n- recorded by: {}\n",
            e.id,
            e.title.replace(['<', '>'], ""),
            e.priority.as_deref().unwrap_or("unset"),
            e.seen,
            e.session,
        ));
        if !e.tried.is_empty() {
            out.push_str(&format!(
                "- capabilities considered: {}\n",
                e.tried.join(", ")
            ));
        }
        out.push_str(&format!(
            "\n**Goal**\n\n{}\n\n**Why it is missing**\n\n{}\n",
            quote(&e.goal),
            quote(&e.why_missing)
        ));
    }
    out
}

/// `backlog.export` — the document the user sends to the dev team.
pub struct BacklogExportCapability;

#[async_trait]
impl Capability for BacklogExportCapability {
    fn name(&self) -> &'static str {
        "backlog.export"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "format": { "type": "string", "enum": ["md", "json"] },
                    "ids": { "type": "array", "items": { "type": "integer" } }
                },
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "format": { "type": "string" },
                    "count": { "type": "integer" },
                    "document": { "type": "string" }
                },
                "required": ["format", "count", "document"]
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
        let format = input["format"].as_str().unwrap_or("md");
        if !matches!(format, "md" | "json") {
            return Err(CapabilityError::InvalidInput(
                "format must be \"md\" or \"json\"".into(),
            ));
        }
        let ids: Option<Vec<i64>> = input["ids"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_i64).collect());
        let entries = ctx
            .inventory
            .backlog()
            .export(ids.as_deref())
            .await
            .map_err(map_err)?;
        let document = if format == "json" {
            serde_json::to_string_pretty(&json!({
                "schema": "remotease.backlog/1",
                "entries": entries,
            }))
            .map_err(|e| CapabilityError::Internal(e.to_string()))?
        } else {
            render_markdown(&entries)
        };
        Ok(json!({ "format": format, "count": entries.len(), "document": document }))
    }
}

#[cfg(test)]
mod tests {
    use super::looks_secret;

    #[test]
    fn flags_secret_shapes_but_not_prose() {
        assert!(looks_secret("use key:01J8Z3Y2K9X4M5N6P7Q8R9S0TV please"));
        assert!(looks_secret("token ghp_abcdefghijklmnopqrstuvwx"));
        assert!(looks_secret("-----BEGIN OPENSSH PRIVATE KEY-----"));
        assert!(!looks_secret("Order a pizza: cheese, extra olives"));
        assert!(!looks_secret("restore from backup: yesterday"));
    }
}

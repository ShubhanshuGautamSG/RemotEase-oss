//! `remotease backlog *` — what the operator couldn't do yet; the CLI
//! face of the Backlog page. Runs as the human actor, so triage and
//! export (both `human_only`) work here but never for an agent.

use std::path::PathBuf;

use anyhow::{Context, Result};
use remotease_core::config::Config;
use serde_json::json;

use crate::cli::args::BacklogCommands;
use crate::cli::out::Out;
use crate::cli::table;
use crate::cli::transport::Transport;

pub async fn backlog(config: &Config, out: &Out, command: BacklogCommands) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    match command {
        BacklogCommands::List { status } => list(&t, out, status).await,
        BacklogCommands::Export { format, to } => export(&t, out, &format, to).await,
        BacklogCommands::Done { id } => set(&t, out, id, "done").await,
        BacklogCommands::Dismiss { id } => set(&t, out, id, "wontfix").await,
        BacklogCommands::Reopen { id } => set(&t, out, id, "open").await,
    }
}

async fn list(t: &Transport, out: &Out, status: Option<String>) -> Result<()> {
    let input = match status {
        Some(s) => json!({ "status": s }),
        None => json!({}),
    };
    let v = t.cap("backlog.list", input).await?;
    out.emit(&v, |o, v| {
        let rows: Vec<Vec<String>> = v["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|e| {
                vec![
                    e["id"].to_string(),
                    o.state_text(e["status"].as_str().unwrap_or("")),
                    e["priority"].as_str().unwrap_or("—").to_string(),
                    format!("{}×", e["seen"]),
                    e["title"].as_str().unwrap_or("").to_string(),
                ]
            })
            .collect();
        table::render_or_empty(
            o,
            &["ID", "STATUS", "PRIORITY", "ASKED", "TITLE"],
            rows,
            "nothing in the backlog — the operator files here when Remotease can't do something",
        );
    });
    Ok(())
}

async fn export(t: &Transport, out: &Out, format: &str, to: Option<PathBuf>) -> Result<()> {
    let v = t.cap("backlog.export", json!({ "format": format })).await?;
    let count = v["count"].as_u64().unwrap_or(0);
    let doc = v["document"].as_str().unwrap_or_default();
    match to {
        Some(path) => {
            std::fs::write(&path, doc).with_context(|| format!("writing {}", path.display()))?;
            out.emit(&json!({ "count": count, "path": path }), |o, _| {
                o.success(format!(
                    "exported {count} suggestion(s) to {} — send it to the Remotease team",
                    path.display()
                ));
            });
        }
        // No file: the document itself is the output, so it pipes cleanly.
        None => out.emit(&v, |_, _| print!("{doc}")),
    }
    Ok(())
}

async fn set(t: &Transport, out: &Out, id: i64, status: &str) -> Result<()> {
    let v = t
        .cap("backlog.update", json!({ "id": id, "status": status }))
        .await?;
    out.emit(&v, |o, v| {
        o.success(format!(
            "#{id} {}: {}",
            match status {
                "done" => "marked done",
                "wontfix" => "dismissed",
                _ => "reopened",
            },
            v["entry"]["title"].as_str().unwrap_or("")
        ));
    });
    Ok(())
}

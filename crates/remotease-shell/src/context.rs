//! Context bootstrap written on every shell open: `{data_dir}/context.md`
//! plus the MCP client config fragment CLIs are pointed at via
//! `REMOTEASE_MCP_CONFIG`.
//!
//! The doc carries inventory names/statuses, installed app scopes, and
//! recent jobs — opaque `kind:ulid` refs only. This crate has no
//! `remotease-secrets` dependency at all, so secret material cannot be
//! rendered here by construction.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_registry::{Actor, Registry};
use serde_json::json;

use crate::ShellError;

pub const CONTEXT_FILE_NAME: &str = "context.md";
const MCP_CONFIG_FILE_NAME: &str = "remotease.mcp.json";
const RECENT_JOBS: usize = 10;

/// (Re)write `context.md` from live platform state. Called on every `open`
/// so the doc reflects the moment the shell started.
pub(crate) async fn write_context(
    registry: &Registry,
    inventory: &Inventory,
    jobs: &Jobs,
    data_dir: &Path,
) -> Result<PathBuf, ShellError> {
    let doc = render(registry, inventory, jobs).await?;
    let path = data_dir.join(CONTEXT_FILE_NAME);
    tokio::fs::write(&path, doc).await?;
    Ok(path)
}

/// Write the MCP client config fragment the spawned CLI is pointed at via
/// `REMOTEASE_MCP_CONFIG`. Stdio transport: the client launches the
/// remotease binary's `mcp` subcommand against this data dir and attaches
/// directly.
pub(crate) async fn write_mcp_config(data_dir: &Path) -> Result<PathBuf, ShellError> {
    let path = data_dir.join(MCP_CONFIG_FILE_NAME);
    let fragment = json!({
        "mcpServers": {
            "remotease": {
                "command": std::env::current_exe()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "remotease".to_string()),
                "args": ["--data-dir", data_dir.to_string_lossy(), "mcp"],
            }
        }
    });
    tokio::fs::write(&path, serde_json::to_string_pretty(&fragment)?).await?;
    Ok(path)
}

/// The context doc as a string — `open_remote` ships it to the box over
/// `ssh.exec` instead of writing it into `data_dir`.
pub(crate) async fn render(
    registry: &Registry,
    inventory: &Inventory,
    jobs: &Jobs,
) -> Result<String, ShellError> {
    let mut doc = String::from(
        "# Remotease platform context\n\n\
         Managed VPSes, installed apps, and recent jobs. Invoke actions\n\
         through the `remotease` MCP tools — they carry the same auth,\n\
         approval gates, and audit as the web UI. Strings like\n\
         `ssh_key:01J…` / `password:01J…` are opaque secret refs; the\n\
         material behind them is never available to you.\n\n",
    );

    let vps = inventory.list_vps().await?;
    doc.push_str("## VPS inventory\n");
    if vps.is_empty() {
        doc.push_str("- (none)\n");
    }
    for v in &vps {
        let status = serde_json::to_value(v.status)
            .ok()
            .and_then(|s| s.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_string());
        let mut line = format!(
            "- {} — {}:{} (user {}), status: {}",
            v.name, v.ip, v.ssh_port, v.ssh_user, status
        );
        if let Some(provider) = &v.provider {
            line.push_str(&format!(", provider {provider}"));
        }
        if let Some(r) = &v.key_ref {
            line.push_str(&format!(", key ref `{r}`"));
        }
        if let Some(r) = &v.password_ref {
            line.push_str(&format!(", password ref `{r}`"));
        }
        line.push('\n');
        doc.push_str(&line);
    }

    doc.push_str("\n## Installed apps\n");
    for app in installed_apps(registry, inventory).await? {
        doc.push_str(&format!("- {app}\n"));
    }

    doc.push_str("\n## Recent jobs\n");
    let jobs = jobs.list().await?;
    if jobs.is_empty() {
        doc.push_str("- (none)\n");
    }
    for j in jobs.iter().rev().take(RECENT_JOBS) {
        let mut line = format!("- #{} {} {}", j.id.0, j.capability, j.state.as_str());
        if let Some(detail) = &j.checkpoint {
            line.push_str(&format!(" ({detail})"));
        }
        line.push('\n');
        doc.push_str(&line);
    }
    Ok(doc)
}

/// Installed apps are the union of registered capability namespaces
/// (`vps.harden` → `vps`) and non-internal `app_kv` scopes (`_`-prefixed
/// scopes like `_jobs` are platform plumbing, not apps).
async fn installed_apps(
    registry: &Registry,
    inventory: &Inventory,
) -> Result<Vec<String>, ShellError> {
    let mut apps: BTreeSet<String> = registry
        .list(&Actor::Human)
        .iter()
        .filter_map(|meta| meta.name.split('.').next().map(str::to_owned))
        .collect();
    let rows: Vec<(String,)> = sqlx::query_as("SELECT DISTINCT app_id FROM app_kv")
        .fetch_all(inventory.pool())
        .await?;
    for (app_id,) in rows {
        if !app_id.starts_with('_') {
            apps.insert(app_id);
        }
    }
    Ok(apps.into_iter().collect())
}

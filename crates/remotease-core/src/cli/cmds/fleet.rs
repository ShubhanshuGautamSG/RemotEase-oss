//! `remotease fleet *` — the AI CLI fleet manager; the CLI face of the
//! Fleet page.

use anyhow::Result;
use remotease_core::config::Config;
use serde_json::json;

use crate::cli::args::FleetCommands;
use crate::cli::out::Out;
use crate::cli::transport::Transport;
use crate::cli::{prompt, table};

pub async fn fleet(config: &Config, out: &Out, command: FleetCommands) -> Result<()> {
    match command {
        FleetCommands::List { vps } => list(config, out, &vps, false).await,
        FleetCommands::Status { vps } => list(config, out, &vps, true).await,
        FleetCommands::Install { vps, tool } => {
            change(config, out, &vps, &tool, "clis.install").await
        }
        FleetCommands::Upgrade { vps, tool } => {
            change(config, out, &vps, &tool, "clis.upgrade").await
        }
        FleetCommands::Remove { vps, tool } => {
            change(config, out, &vps, &tool, "clis.remove").await
        }
    }
}

async fn list(config: &Config, out: &Out, vps: &str, verbose: bool) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let spinner = out.spinner(format!("probing tools on {vps}"));
    let res = t.cap("clis.list", json!({ "vps_id": id })).await;
    spinner.finish_and_clear();
    let v = res?;
    out.emit(&v, |o, v| {
        let tools = v["tools"].as_array().cloned().unwrap_or_default();
        let rows: Vec<Vec<String>> = tools
            .iter()
            .map(|t| {
                let installed = t["installed"].as_bool().unwrap_or(false);
                let mut row = vec![
                    t["name"].as_str().unwrap_or("").to_string(),
                    if installed {
                        o.state_text("installed")
                    } else {
                        "—".to_string()
                    },
                    t["version"].as_str().unwrap_or("—").to_string(),
                ];
                if verbose {
                    row.push(t["path"].as_str().unwrap_or("—").to_string());
                    row.push(t["config_dir"].as_str().unwrap_or("—").to_string());
                }
                row
            })
            .collect();
        let mut headers = vec!["TOOL", "STATE", "VERSION"];
        if verbose {
            headers.push("PATH");
            headers.push("CONFIG");
        }
        table::render_or_empty(
            o,
            &headers,
            rows,
            "no tools reported — the host may be unreachable; `hosts probe` first",
        );
    });
    Ok(())
}

async fn change(config: &Config, out: &Out, vps: &str, tool: &str, cap: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let verb = match cap {
        "clis.install" => "install",
        "clis.upgrade" => "upgrade",
        _ => "remove",
    };
    if cap == "clis.remove" && !out.yes {
        let ok = if out.tty_in {
            prompt::confirm(&format!("Remove {tool} from {vps}?"), false)?
        } else {
            anyhow::bail!("refusing to remove {tool} from {vps} without -y")
        };
        if !ok {
            out.note("unchanged");
            return Ok(());
        }
    }
    let v =
        crate::cli::submit_job(&t, out, cap, json!({ "vps_id": id, "tool": tool }), cap).await?;
    out.emit(&v, |o, _| {
        o.success(format!("{verb}: {tool} on {vps}"));
    });
    Ok(())
}

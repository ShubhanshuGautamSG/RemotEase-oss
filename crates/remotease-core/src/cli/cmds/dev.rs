//! `remotease dev *` — remotease-dev workspaces on managed hosts; the
//! CLI face of the Dev page.

use anyhow::Result;
use remotease_core::config::Config;
use serde_json::json;

use crate::cli::args::DevCommands;
use crate::cli::out::{Out, kv_block};
use crate::cli::transport::Transport;
use crate::cli::{prompt, table};

pub async fn dev(config: &Config, out: &Out, command: DevCommands) -> Result<()> {
    match command {
        DevCommands::Status { vps } => status(config, out, &vps).await,
        DevCommands::Setup {
            vps,
            workspace,
            release_url,
        } => setup(config, out, &vps, workspace, release_url).await,
        DevCommands::Open { vps, workspace } => open(config, out, &vps, workspace).await,
        DevCommands::Close { vps, workspace } => close(config, out, &vps, workspace).await,
        DevCommands::Ssh { vps, workspace } => ssh(config, out, &vps, workspace).await,
        DevCommands::Uninstall { vps, workspace } => uninstall(config, out, &vps, workspace).await,
    }
}

async fn status(config: &Config, out: &Out, vps: &str) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let v = t.cap("dev.status", json!({ "vps_id": id })).await?;
    out.emit(&v, |o, v| {
        let installed = v["installed"].as_bool().unwrap_or(false);
        let rows: Vec<(&str, String)> = vec![
            (
                "installed",
                o.state_text(if installed { "yes" } else { "no" }),
            ),
            ("version", v["version"].as_str().unwrap_or("—").to_string()),
            ("workspaces", v["workspaces"].to_string()),
        ];
        println!("{}", kv_block(o, &rows));
        if let Some(ws) = v["workspaces"].as_array() {
            let rows: Vec<Vec<String>> = ws
                .iter()
                .map(|w| {
                    vec![
                        w["workspace"].as_str().unwrap_or("").to_string(),
                        w["state"].as_str().unwrap_or("—").to_string(),
                        w["url"].as_str().unwrap_or("—").to_string(),
                    ]
                })
                .collect();
            table::render_or_empty(o, &["WORKSPACE", "STATE", "URL"], rows, "");
        }
    });
    Ok(())
}

async fn setup(
    config: &Config,
    out: &Out,
    vps: &str,
    workspace: Option<String>,
    release_url: Option<String>,
) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let mut input = json!({ "vps_id": id });
    if let Some(w) = workspace {
        input["workspace"] = json!(w);
    }
    if let Some(u) = release_url {
        input["release_url"] = json!(u);
    }
    let v = crate::cli::submit_job(&t, out, "dev.setup", input, "dev.setup").await?;
    out.emit(&v, |o, _| {
        o.success(format!("remotease-dev set up on {vps}"))
    });
    Ok(())
}

async fn open(config: &Config, out: &Out, vps: &str, workspace: Option<String>) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let mut input = json!({ "vps_id": id });
    if let Some(w) = workspace {
        input["workspace"] = json!(w);
    }
    let spinner = out.spinner("opening workspace tunnel");
    let res = t.cap("dev.open", input).await;
    spinner.finish_and_clear();
    let v = res?;
    out.emit(&v, |o, v| {
        let rows: Vec<(&str, String)> = vec![
            ("url", v["url"].as_str().unwrap_or("—").to_string()),
            ("local port", v["local_port"].to_string()),
            ("ssh alias", v["alias"].as_str().unwrap_or("—").to_string()),
        ];
        println!("{}", kv_block(o, &rows));
        o.hint(format!(
            "open {} in a browser, or `remotease dev ssh {vps}`",
            v["url"].as_str().unwrap_or("the url")
        ));
    });
    Ok(())
}

async fn close(config: &Config, out: &Out, vps: &str, workspace: Option<String>) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let mut input = json!({ "vps_id": id });
    if let Some(w) = workspace {
        input["workspace"] = json!(w);
    }
    let v = t.cap("dev.close", input).await?;
    out.emit(&v, |o, _| o.success("workspace closed"));
    Ok(())
}

async fn ssh(config: &Config, out: &Out, vps: &str, workspace: Option<String>) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let mut input = json!({ "vps_id": id });
    if let Some(w) = workspace {
        input["workspace"] = json!(w);
    }
    let v = t.cap("dev.remote_ssh", input).await?;
    out.emit(&v, |o, v| {
        let alias = v["alias"].as_str().unwrap_or("—").to_string();
        println!("{}", kv_block(o, &[("ssh alias", alias.clone())]));
        o.hint(format!(
            "connect with `ssh {alias}` — the profile is already written"
        ));
    });
    Ok(())
}

async fn uninstall(config: &Config, out: &Out, vps: &str, workspace: Option<String>) -> Result<()> {
    if !out.yes {
        let ok = if out.tty_in {
            prompt::confirm(
                &format!("Remove remotease-dev from {vps}? Workspaces stay on the host."),
                false,
            )?
        } else {
            anyhow::bail!("refusing to uninstall remotease-dev on {vps} without -y")
        };
        if !ok {
            out.note("unchanged");
            return Ok(());
        }
    }
    let t = Transport::resolve(config, out, out.local).await?;
    let id = crate::cli::resolve_vps(&t, vps).await?;
    let mut input = json!({ "vps_id": id });
    if let Some(w) = workspace {
        input["workspace"] = json!(w);
    }
    let v = crate::cli::submit_job(&t, out, "dev.uninstall", input, "dev.uninstall").await?;
    out.emit(&v, |o, _| {
        o.success(format!("remotease-dev removed from {vps}"))
    });
    Ok(())
}

//! `remotease jobs *` — the durable job runner's CLI face. `watch`
//! streams `/ws/jobs/{id}` live and handles approval prompts inline.

use anyhow::Result;
use remotease_core::config::Config;
use serde_json::{Value, json};

use crate::cli::args::JobsCommands;
use crate::cli::out::{Out, kv_block};
use crate::cli::transport::Transport;
use crate::cli::{prompt, table, theme};

pub async fn jobs(config: &Config, out: &Out, command: JobsCommands) -> Result<()> {
    match command {
        JobsCommands::List { all } => list(config, out, all).await,
        JobsCommands::Show { id } => show(config, out, id).await,
        JobsCommands::Watch { id } => watch(config, out, id).await,
        JobsCommands::Approve { id } => approve(config, out, id).await,
        JobsCommands::Log { id } => log(config, out, id).await,
    }
}

fn job_state(v: &Value) -> &str {
    v["state"]["state"].as_str().unwrap_or("unknown")
}

fn job_detail(v: &Value) -> String {
    v["state"]["step"]
        .as_str()
        .or_else(|| v["state"]["error"].as_str())
        .unwrap_or("")
        .to_string()
}

fn fmt_time(unix: &Value) -> String {
    unix.as_i64()
        .map(|t| {
            // Human time without a chrono dep — jobs carry unix secs.
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64
                - t;
            if secs < 60 {
                format!("{secs}s ago")
            } else if secs < 3600 {
                format!("{}m ago", secs / 60)
            } else if secs < 86400 {
                format!("{}h ago", secs / 3600)
            } else {
                format!("{}d ago", secs / 86400)
            }
        })
        .unwrap_or_default()
}

async fn list(config: &Config, out: &Out, all: bool) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.jobs().await?;
    out.emit(&v, |o, v| {
        let mut jobs: Vec<&Value> = v
            .as_array()
            .map(|js| js.iter().collect())
            .unwrap_or_default();
        if !all {
            jobs.retain(|j| {
                matches!(job_state(j), "queued" | "running" | "awaiting")
                    || j["updated_at"].as_i64().is_some_and(|u| {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs() as i64;
                        now - u < 3600
                    })
            });
        }
        let rows: Vec<Vec<String>> = jobs
            .iter()
            .map(|j| {
                let st = job_state(j);
                let detail = job_detail(j);
                vec![
                    format!("#{}", j["id"]),
                    j["capability"].as_str().unwrap_or("").to_string(),
                    j["actor"].as_str().unwrap_or("").to_string(),
                    format!("{} {}", theme::job_state_glyph(st), o.state_text(st)),
                    detail,
                    fmt_time(&j["updated_at"]),
                ]
            })
            .collect();
        table::render_or_empty(
            o,
            &["ID", "CAPABILITY", "ACTOR", "STATE", "DETAIL", "UPDATED"],
            rows,
            "no jobs — submits land here (`remotease jobs list --all` includes finished ones)",
        );
    });
    Ok(())
}

async fn show(config: &Config, out: &Out, id: i64) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let v = t.job(id).await?;
    out.emit(&v, |o, v| {
        let rows: Vec<(&str, String)> = vec![
            ("id", format!("#{}", v["id"])),
            (
                "capability",
                v["capability"].as_str().unwrap_or("").to_string(),
            ),
            ("state", o.state_text(job_state(v))),
            ("detail", job_detail(v)),
            ("actor", v["actor"].as_str().unwrap_or("").to_string()),
            ("created", fmt_time(&v["created_at"])),
            ("updated", fmt_time(&v["updated_at"])),
            (
                "needs approval",
                v["requires_approval"]
                    .as_bool()
                    .unwrap_or(false)
                    .to_string(),
            ),
        ];
        println!("{}", kv_block(o, &rows));
    });
    Ok(())
}

/// `jobs watch <id>` — same stream as `run_job` minus the submit: live
/// log lines on stderr, parked checkpoints prompt inline, `-y`
/// auto-approves.
async fn watch(config: &Config, out: &Out, id: i64) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    out.note(format!("watching job #{id}"));
    crate::cli::run_job(&t, out, id, "the job").await?;
    out.success(format!("job #{id} done"));
    Ok(())
}

async fn approve(config: &Config, out: &Out, id: i64) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    // Show what you're releasing before releasing it.
    let job = t.job(id).await?;
    let step = job_detail(&job);
    if !step.is_empty() {
        out.note(format!("job #{id} is parked at '{step}'"));
    }
    if !out.yes && out.tty_in && !prompt::confirm(&format!("Approve job #{id}?"), false)? {
        out.note("unchanged");
        return Ok(());
    }
    t.approve(id, &step).await?;
    out.success(format!("job #{id} approved"));
    Ok(())
}

async fn log(config: &Config, out: &Out, id: i64) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let lines = t.job_log(id).await?;
    if matches!(
        out.mode,
        crate::cli::out::Mode::Json | crate::cli::out::Mode::Yaml
    ) {
        out.emit(&json!({ "lines": lines }), |_, _| {});
        return Ok(());
    }
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

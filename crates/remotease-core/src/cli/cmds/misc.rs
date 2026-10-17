//! Overview (bare `remotease`), `status`, `init`, `cap`, `config` —
//! the cross-cutting commands that don't belong to one domain.

use anyhow::Result;
use remotease_core::config::Config;
use serde_json::json;

use super::{hosts, providers, vm};
use crate::cli::args::ConfigCommands;
use crate::cli::out::{Mode, Out, kv_block};
use crate::cli::table;
use crate::cli::transport::Transport;

/// Bare `remotease` — a styled overview: brand, version, where the UI
/// lives, and the handful of commands that get a new user moving.
pub async fn overview(config: &Config, out: &Out) -> Result<()> {
    if matches!(out.mode, Mode::Json | Mode::Yaml) {
        out.emit(
            &json!({
                "name": "remotease",
                "version": remotease_core::build_info::LONG,
                "bind": config.bind.to_string(),
                "data_dir": config.data_dir.display().to_string(),
                "ui": format!("http://{}", config.bind),
            }),
            |_, _| {},
        );
        return Ok(());
    }
    let version = remotease_core::build_info::LONG;
    // `localhost`, not the bare IP: passkeys (WebAuthn) refuse IP origins.
    let ui = if config.bind.ip().is_loopback() {
        format!("http://localhost:{}", config.bind.port())
    } else {
        format!("http://{}", config.bind)
    };
    if out.color {
        use owo_colors::OwoColorize;
        println!("{}", "remotease".bold().cyan());
        println!("{}", version.dimmed());
        println!();
        println!("  {}  {}", "UI".dimmed(), ui.bold());
    } else {
        println!("remotease {version}");
        println!("UI: {ui}");
    }
    let g = out.glyphs;
    let rows: Vec<(&str, &str)> = vec![
        ("serve", "run the platform + web UI (this is the server)"),
        ("token show", "the sign-in token the web UI asks for"),
        ("dash", "full-screen dashboard"),
        (
            "init",
            "guided onboarding — import a host or link a provider",
        ),
        ("status", "platform health + inventory counts"),
        ("hosts list", "managed machines"),
        ("market search", "browse cloud plans to provision"),
        ("jobs list", "every running and recent job"),
        ("--help", "the full command surface"),
    ];
    println!();
    for (cmd, desc) in rows {
        if out.color {
            use owo_colors::OwoColorize;
            println!("  {} {:<14} {}", g.bullet, cmd.cyan(), desc.dimmed());
        } else {
            println!("  {} {:<14} {}", g.bullet, cmd, desc);
        }
    }
    println!();
    Ok(())
}

/// `remotease status` — health, version, inventory/job counts. Bridges
/// to serve when up; reads the local platform otherwise.
pub async fn status(config: &Config, out: &Out) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    let hosts = t.cap("inventory.vps.list", json!({})).await?;
    let jobs = t.jobs().await?;
    let providers = t.cap("provider.list", json!({})).await.unwrap_or(json!([]));
    let vms = t.cap("localvm.list", json!({})).await.unwrap_or(json!({}));

    let n_hosts = hosts.as_array().map(Vec::len).unwrap_or(0);
    let n_jobs = jobs.as_array().map(Vec::len).unwrap_or(0);
    let live = jobs
        .as_array()
        .map(|js| {
            js.iter()
                .filter(|j| {
                    matches!(
                        j["state"]["state"].as_str(),
                        Some("queued" | "running" | "awaiting")
                    )
                })
                .count()
        })
        .unwrap_or(0);
    let linked = providers
        .as_array()
        .map(|ps| ps.iter().filter(|p| p["linked"] == true).count())
        .unwrap_or(0);
    let n_vms = vms["vms"].as_array().map(Vec::len).unwrap_or(0);
    let bridged = matches!(t, Transport::Bridged(_));
    let passkeys = t.passkeys_required().await.unwrap_or(false);

    let payload = json!({
        "version": remotease_core::build_info::LONG,
        "bind": config.bind.to_string(),
        "mode": if bridged { "bridged" } else { "local" },
        "data_dir": config.data_dir.display().to_string(),
        "hosts": n_hosts,
        "jobs": n_jobs,
        "jobs_live": live,
        "providers_linked": linked,
        "vms": n_vms,
        "approvals": if passkeys { "passkey" } else { "token" },
    });
    out.emit(&payload, |o, v| {
        let rows: Vec<(&str, String)> = vec![
            ("version", v["version"].as_str().unwrap_or("").to_string()),
            (
                "serve",
                format!(
                    "{} ({})",
                    v["bind"].as_str().unwrap_or(""),
                    v["mode"].as_str().unwrap_or("")
                ),
            ),
            ("data dir", v["data_dir"].as_str().unwrap_or("").to_string()),
            ("hosts", v["hosts"].to_string()),
            ("providers linked", v["providers_linked"].to_string()),
            ("jobs", format!("{} ({} live)", v["jobs"], v["jobs_live"])),
            ("local VMs", v["vms"].to_string()),
            (
                "approvals",
                if v["approvals"] == "passkey" {
                    "passkey required (approve in the browser)".to_string()
                } else {
                    "session token only — add a passkey on the Jobs page".to_string()
                },
            ),
        ];
        println!("{}", kv_block(o, &rows));
    });
    Ok(())
}

/// `remotease init` — first-run wizard: pick "import a host" or "link a
/// provider", hand off to that wizard, then show next steps.
pub async fn init(config: &Config, out: &Out) -> Result<()> {
    if !out.tty_in {
        anyhow::bail!(
            "`remotease init` is interactive — use `remotease hosts import --ip …` or `remotease providers add <provider>` on scripts"
        )
    }
    out.step("Remotease onboarding");
    let choice = crate::cli::prompt::select(
        "What do you want to set up first?",
        &[
            "Get a free server (Oracle Cloud)".to_string(),
            "Import an existing server (SSH)".to_string(),
            "Link a cloud provider".to_string(),
            "Create a local VM".to_string(),
            "Just show me around".to_string(),
        ],
    )?;
    match choice {
        0 => free_server(config, out).await?,
        1 => {
            hosts::import(config, out, hosts::ImportOpts::default()).await?;
        }
        2 => {
            let provider = crate::cli::prompt::input(
                "Provider id (digitalocean, hetzner, vultr, linode, oracle)",
                Some("digitalocean"),
            )?;
            providers::add(config, out, &provider, None).await?;
        }
        3 => {
            vm::deploy(config, out, None, None, None, None, None, None, None).await?;
        }
        _ => {
            out.note(
                "run `remotease` for the command overview, or `remotease dash` once serve is up",
            );
        }
    }
    Ok(())
}

/// The guided free-server path: account → API key → one command. Mirrors
/// the Marketplace card in the web UI.
async fn free_server(config: &Config, out: &Out) -> Result<()> {
    out.note("Oracle Cloud's Always Free tier gives you a real server at no cost.");
    out.note("1. Create a free account:  https://signup.cloud.oracle.com/");
    out.note(
        "2. In the Console open your profile → API keys → Add API key → Generate API key \
         pair, download the private key, then Add. Save the configuration preview it shows \
         as ~/.oci/config (set key_file= to the downloaded key).",
    );
    if !crate::cli::prompt::confirm("Is that done?", false)? {
        out.note("Come back with `remotease init` once your Oracle API key is ready.");
        return Ok(());
    }
    providers::add(config, out, "oracle", None).await?;
    providers::check(config, out, "oracle").await?;
    if crate::cli::prompt::confirm("Create the free server now (2 vCPU / 12 GB ARM)?", true)? {
        let name = crate::cli::prompt::input("Name for the server", Some("free-1"))?;
        providers::provision(
            config,
            out,
            Some("oracle".into()),
            Some("a1-2-12".into()),
            Some("home".into()),
            Some(name),
        )
        .await?;
    } else {
        out.note(
            "Later: `remotease market provision --provider oracle` (or the Marketplace page).",
        );
    }
    Ok(())
}

/// `remotease cap` — list every capability, describe one, or invoke it.
pub async fn cap(
    config: &Config,
    out: &Out,
    name: Option<String>,
    input: Option<String>,
    describe: bool,
) -> Result<()> {
    let t = Transport::resolve(config, out, out.local).await?;
    match (name, describe) {
        (None, _) => {
            let metas = t.capabilities().await?;
            out.emit(&metas, |o, v| {
                let rows: Vec<Vec<String>> = v
                    .as_array()
                    .map(|ms| {
                        ms.iter()
                            .map(|m| {
                                let mut flags = Vec::new();
                                if m["flags"]["destructive"] == true {
                                    flags.push("destructive");
                                }
                                if m["flags"]["human_only"] == true {
                                    flags.push("human-only");
                                }
                                if m["flags"]["long_running"] == true {
                                    flags.push("job");
                                }
                                vec![
                                    m["name"].as_str().unwrap_or("").to_string(),
                                    flags.join(","),
                                ]
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                table::render_or_empty(
                    o,
                    &["CAPABILITY", "FLAGS"],
                    rows,
                    "no capabilities registered",
                );
            });
            Ok(())
        }
        (Some(name), true) => {
            let metas = t.capabilities().await?;
            let meta = metas
                .as_array()
                .and_then(|ms| ms.iter().find(|m| m["name"].as_str() == Some(&name)))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no capability named {name:?}"))?;
            out.emit(&meta, |o, v| {
                let flags = &v["flags"];
                println!(
                    "{}",
                    kv_block(
                        o,
                        &[
                            ("name", v["name"].as_str().unwrap_or("").to_string()),
                            (
                                "destructive",
                                flags["destructive"].as_bool().unwrap_or(false).to_string(),
                            ),
                            (
                                "human-only",
                                flags["human_only"].as_bool().unwrap_or(false).to_string(),
                            ),
                            (
                                "job",
                                flags["long_running"].as_bool().unwrap_or(false).to_string(),
                            ),
                        ],
                    )
                );
                println!();
                println!("input schema:");
                println!(
                    "{}",
                    serde_json::to_string_pretty(&v["schema"]["input"]).unwrap_or_default()
                );
                println!("output schema:");
                println!(
                    "{}",
                    serde_json::to_string_pretty(&v["schema"]["output"]).unwrap_or_default()
                );
            });
            Ok(())
        }
        (Some(name), false) => {
            let input = crate::cli::out::json_input(input.as_deref())?;
            let spinner = out.spinner(format!("calling {name}"));
            let res = t.cap(&name, input).await;
            spinner.finish_and_clear();
            let v = res?;
            // A job-submitting cap returns {job_id} — take it through the
            // watch flow so the user sees progress + approval gates.
            if let Some(job_id) = v["job_id"].as_i64() {
                let result = crate::cli::run_job(&t, out, job_id, &name).await?;
                out.emit(&result, |_, r| {
                    println!("{}", serde_json::to_string_pretty(r).unwrap_or_default())
                });
                return Ok(());
            }
            out.emit(&v, |_, r| {
                println!("{}", serde_json::to_string_pretty(r).unwrap_or_default())
            });
            Ok(())
        }
    }
}

/// `remotease config show|path`.
pub async fn config(
    config: &Config,
    config_path: Option<&std::path::Path>,
    out: &Out,
    command: ConfigCommands,
) -> Result<()> {
    match command {
        ConfigCommands::Path => {
            let path = config_path
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| config.data_dir.join("config.json"));
            println!("{}", path.display());
        }
        ConfigCommands::Show => {
            let payload = json!({
                "bind": config.bind.to_string(),
                "data_dir": config.data_dir.display().to_string(),
                "session_token": config.session_token,
                "rate_limit_per_sec": config.rate_limit_per_sec,
                "plugin_index_url": config.plugin_index_url,
                "telemetry_enabled": config.telemetry_enabled,
                "job_log_retention_days": config.job_log_retention_days,
            });
            out.emit(&payload, |o, v| {
                let mut redacted = v.clone();
                redacted["session_token"] = json!("••• (config.session_token)");
                let rows: Vec<(&str, String)> = vec![
                    ("bind", redacted["bind"].as_str().unwrap_or("").to_string()),
                    (
                        "data dir",
                        redacted["data_dir"].as_str().unwrap_or("").to_string(),
                    ),
                    (
                        "session token",
                        redacted["session_token"].as_str().unwrap_or("").to_string(),
                    ),
                    ("rate limit", redacted["rate_limit_per_sec"].to_string()),
                    (
                        "plugin index",
                        redacted["plugin_index_url"]
                            .as_str()
                            .unwrap_or("")
                            .to_string(),
                    ),
                    ("telemetry", redacted["telemetry_enabled"].to_string()),
                    (
                        "job log retention",
                        match redacted["job_log_retention_days"].as_u64() {
                            Some(0) => "forever".to_string(),
                            Some(d) => format!("{d} days"),
                            None => String::new(),
                        },
                    ),
                ];
                println!("{}", kv_block(o, &rows));
            });
        }
    }
    Ok(())
}

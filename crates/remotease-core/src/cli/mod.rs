//! The Remotease CLI — every web-UI surface reachable from a terminal.
//! `cli::run` dispatches on the parsed [`args::Cli`]; `mod platform`
//! (the same stores `serve` opens) backs `--local` mode.

pub(crate) mod args;
pub(crate) mod client;
pub(crate) mod cmds;
pub(crate) mod out;
pub(crate) mod prompt;
pub(crate) mod table;
pub(crate) mod theme;
pub(crate) mod transport;
pub(crate) mod tui;

pub use args::{Cli, Commands};
pub use out::{Out, report_error};

use crate::platform;
use anyhow::{Context, Result};
use remotease_core::config::Config;
use serde_json::Value;

use transport::Transport;

/// Entry point called from `main()` once the Cli is parsed.
pub async fn run(cli: Cli) -> Result<()> {
    // `version`/`update`/`completions` are pure binary ops — no data
    // dir, no config file needed.
    match &cli.command {
        // Before anything touches the data dir: lock down, then exec.
        Some(Commands::SandboxExec {
            read_only,
            read_write,
            command,
        }) => {
            let policy = remotease_shell::sandbox::Policy {
                read_only: read_only.clone(),
                read_write: read_write.clone(),
            };
            let (program, args) = command.split_first().expect("clap requires a command");
            let err = remotease_shell::sandbox::exec(&policy, program, args);
            anyhow::bail!("sandbox-exec {program}: {err}");
        }
        Some(Commands::Token {
            action: args::TokenAction::Show,
        }) => {
            let config = Config::load(cli.config.as_deref(), cli.data_dir.as_deref())?;
            println!("{}", config.session_token);
            return Ok(());
        }
        Some(Commands::Token {
            action: args::TokenAction::Rotate,
        }) => {
            let token = remotease_core::config::Config::rotate_session_token(
                cli.config.as_deref(),
                cli.data_dir.as_deref(),
            )?;
            println!("session token rotated: {token}");
            println!("restart `remotease serve` to apply; the old token stops working then");
            return Ok(());
        }
        Some(Commands::Backup { file, no_key }) => {
            let config = Config::load(cli.config.as_deref(), cli.data_dir.as_deref())?;
            let r = remotease_core::backup::create(&config.data_dir, file, !*no_key).await?;
            println!(
                "backup written to {} ({})",
                file.display(),
                r.files.join(", ")
            );
            if r.includes_key {
                println!(
                    "it contains your master key: keep it as private as {}",
                    config.data_dir.display()
                );
            } else {
                println!("master key NOT included: keep secrets.key (or your keyring entry) safe");
            }
            return Ok(());
        }
        Some(Commands::Restore { file, force }) => {
            let config = Config::load(cli.config.as_deref(), cli.data_dir.as_deref())?;
            let files = remotease_core::backup::restore(file, &config.data_dir, *force).await?;
            println!(
                "restored {} into {}",
                files.join(", "),
                config.data_dir.display()
            );
            println!("start `remotease serve`; this install keeps its current session token");
            return Ok(());
        }
        Some(Commands::Version) => {
            use remotease_core::build_info as b;
            Out::new(&cli.global).emit(
                &serde_json::json!({"version": b::VERSION, "commit": b::GIT_SHA, "built": b::BUILD_DATE}),
                |_, _| println!("remotease {}", b::LONG),
            );
            return Ok(());
        }
        Some(Commands::Update { dry_run }) => return crate::update::update(*dry_run).await,
        Some(Commands::Completions { shell }) => {
            let mut cmd = <Cli as clap::CommandFactory>::command();
            // Generate into a buffer first — `completions bash | head`
            // closes the pipe early and a panicking write to a closed
            // stdout is a bad look for a CLI.
            let mut script = Vec::new();
            clap_complete::generate(*shell, &mut cmd, "remotease", &mut script);
            use std::io::Write;
            let _ = std::io::stdout().write_all(&script);
            return Ok(());
        }
        _ => {}
    }

    let config = Config::load(cli.config.as_deref(), cli.data_dir.as_deref())?;
    let out = Out::new(&cli.global);

    // `mcp` mode: stdout is the JSON-RPC channel — logging goes to
    // stderr and nothing is printed to stdout.
    let log_filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        if cli.global.verbose > 0 {
            "remotease=debug"
        } else {
            "remotease=warn"
        }
        .into()
    });
    match cli.command {
        Some(Commands::Mcp) => {
            tracing_subscriber::fmt()
                .with_env_filter(log_filter)
                .with_writer(std::io::stderr)
                .init();
            return platform::mcp(config).await;
        }
        _ => tracing_subscriber::fmt()
            .with_env_filter(log_filter)
            .with_writer(std::io::stderr)
            .init(),
    }

    match cli.command {
        Some(Commands::Serve) => {
            if cli.print_token {
                println!("session token: {}", config.session_token);
            } else {
                println!(
                    "sign in to the app with your session token: run `remotease token show` \
                     (or start with `serve --print-token`)"
                );
            }
            platform::serve(config).await
        }
        Some(Commands::Mcp) => unreachable!("handled above"),
        Some(
            Commands::Version
            | Commands::Token { .. }
            | Commands::Backup { .. }
            | Commands::Restore { .. }
            | Commands::Update { .. }
            | Commands::Completions { .. }
            | Commands::SandboxExec { .. },
        ) => {
            unreachable!("handled before Config::load")
        }
        // Bare `remotease`: the Tauri desktop spawns `serve` explicitly,
        // so a bare run is free to show the overview instead of starting
        // a server the user didn't ask for.
        None if cli.print_token => {
            // `remotease --print-token` on its own: just the token.
            println!("session token: {}", config.session_token);
            Ok(())
        }
        None => cmds::overview(&config, &out).await,
        Some(Commands::Status) => cmds::status(&config, &out).await,
        Some(Commands::Init) => cmds::init(&config, &out).await,
        Some(Commands::Dash) => tui::run(&config).await,
        Some(Commands::Hosts { command }) => cmds::hosts(&config, &out, command).await,
        Some(Commands::Providers { command }) => cmds::providers(&config, &out, command).await,
        Some(Commands::Market { command }) => cmds::market(&config, &out, command).await,
        Some(Commands::Dev { command }) => cmds::dev(&config, &out, command).await,
        Some(Commands::Fleet { command }) => cmds::fleet(&config, &out, command).await,
        Some(Commands::Plugins { command }) => cmds::plugins(config, &out, command).await,
        Some(Commands::Vm { command }) => cmds::vm(&config, &out, command).await,
        Some(Commands::Jobs { command }) => cmds::jobs(&config, &out, command).await,
        Some(Commands::Backlog { command }) => cmds::backlog(&config, &out, command).await,
        Some(Commands::Secrets { command }) => cmds::secrets(&config, &out, command).await,
        Some(Commands::Shell {
            command,
            vps,
            cli,
            cwd,
        }) => cmds::shell(&config, &out, command, vps, cli, cwd).await,
        Some(Commands::Ssh { vps, args }) => cmds::ssh(&config, &out, &vps, args).await,
        Some(Commands::Exec { vps, cmd }) => cmds::exec(&config, &out, &vps, &cmd).await,
        Some(Commands::Cap {
            name,
            input,
            describe,
        }) => cmds::cap(&config, &out, name, input, describe).await,
        Some(Commands::Config { command }) => {
            cmds::config(&config, cli.config.as_deref(), &out, command).await
        }
    }
}

/// Resolve a `<vps>` arg — an inventory id or a name — to the row's id.
/// Names win over raw ids for UX (`remotease ssh web1`), ids still work
/// (`remotease ssh 3`).
async fn resolve_vps(t: &Transport, vps: &str) -> Result<i64> {
    let out = t.cap("inventory.vps.list", serde_json::json!({})).await?;
    let rows = out.as_array().cloned().unwrap_or_default();
    let id_or_name = vps;
    for row in &rows {
        if row["id"]
            .as_i64()
            .is_some_and(|i| i.to_string() == id_or_name)
            || row["name"].as_str() == Some(id_or_name)
        {
            return Ok(row["id"].as_i64().unwrap_or_default());
        }
    }
    anyhow::bail!(
        "no host named or numbered {id_or_name:?} — `remotease hosts list` shows what inventory knows"
    )
}

/// The submit→watch→approve flow every job-returning command shares:
/// invoke the cap, take `job_id` from its reply, stream the job's log
/// (stderr chrome), release parked approvals per `-y`/prompt/non-TTY
/// rules, and return the finished job's result value.
pub(crate) async fn run_job(
    t: &Transport,
    out: &Out,
    job_id: i64,
    approve_label: &str,
) -> Result<Value> {
    let mut final_state = String::new();
    let mut approved_steps: Vec<String> = Vec::new();

    // Watch → on an awaiting checkpoint break out to decide → approve
    // → re-watch (the snapshot covers anything missed). Steps already
    // approved keep the watch running so a replayed snapshot can't
    // prompt twice.
    loop {
        let mut parked_at: Option<String> = None;
        t.watch_job(job_id, &mut |frame| {
            match frame.kind {
                "log" => {
                    // Job output is chrome for the submit-and-watch
                    // flow — stderr, like the spinner.
                    if !out.quiet {
                        if out.color {
                            use owo_colors::OwoColorize;
                            eprintln!(
                                "{}",
                                format!("{} {}", out.glyphs.connector, frame.text).dimmed()
                            );
                        } else {
                            eprintln!("{} {}", out.glyphs.connector, frame.text);
                        }
                    }
                }
                "state" | "snapshot" => {
                    if let Some(s) = &frame.state {
                        final_state = s.clone();
                        if s == "awaiting" {
                            let step = frame.detail.clone().unwrap_or_else(|| "checkpoint".into());
                            if !approved_steps.contains(&step) {
                                parked_at = Some(step);
                                return Ok(false);
                            }
                        }
                    }
                }
                _ => {}
            }
            Ok(true)
        })
        .await?;

        let Some(step) = parked_at else { break };
        let ok = if out.yes {
            out.warn(format!("auto-approving '{step}' — -y was passed"));
            true
        } else if out.tty_in {
            prompt::confirm(&format!("{approve_label} — approve '{step}'?"), false).unwrap_or(false)
        } else {
            out.warn(format!(
                "job #{job_id} parked at '{step}' — approve with `remotease jobs approve {job_id}`"
            ));
            false
        };
        if !ok {
            anyhow::bail!("job #{job_id} is awaiting approval at '{step}'");
        }
        t.approve(job_id, &step).await?;
        approved_steps.push(step);
        out.success("approved — resuming");
    }

    match final_state.as_str() {
        "done" => Ok(t.job_result(job_id).await?),
        "failed" => {
            let job = t.job(job_id).await?;
            anyhow::bail!(
                "job #{job_id} failed: {}",
                job["state"]["error"].as_str().unwrap_or("unknown error")
            )
        }
        "interrupted" => anyhow::bail!("job #{job_id} was interrupted — re-run to retry"),
        "" => anyhow::bail!("job #{job_id} stream ended before a final state arrived"),
        s => anyhow::bail!("job #{job_id} ended in unexpected state {s}"),
    }
}

/// Invoke a job-returning cap: `invoke → take job_id → run_job`.
/// The returned payload is the job's result object.
pub(crate) async fn submit_job(
    t: &Transport,
    out: &Out,
    cap: &str,
    input: Value,
    approve_label: &str,
) -> Result<Value> {
    let reply = t.cap(cap, input).await?;
    let job_id = reply["job_id"]
        .as_i64()
        .with_context(|| format!("{cap} returned no job_id"))?;
    out.note(format!("submitted as job #{job_id}"));
    run_job(t, out, job_id, approve_label).await
}

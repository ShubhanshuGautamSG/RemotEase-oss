use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use remotease_core::config::Config;
use remotease_core::secrets::backends_for;
use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_registry::{DEFAULT_BURST, DEFAULT_RATE_PER_SEC, RateLimiter, Registry};
use remotease_secrets::{KeyBackend, SecretStore, master_key};
use remotease_web::{AppState, PluginInfo};

#[derive(Parser)]
#[command(name = "remotease", version, about = "Remotease control plane")]
struct Cli {
    /// Path to the config file (default: <data-dir>/config.json)
    #[arg(long)]
    config: Option<PathBuf>,

    /// Override the data directory (config file defaults to <data-dir>/config.json)
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Print the session token required by the local web UI
    #[arg(long)]
    print_token: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Open the data stores and serve the web UI + API (default command)
    Serve,
    /// Serve the capability spine as an MCP server over stdio — spawned
    /// agent CLIs attach here via the `remotease.mcp.json` fragment
    Mcp,
    /// Manage wasm plugins installed under <data-dir>/plugins
    Plugins {
        #[command(subcommand)]
        command: PluginsCommands,
    },
}

#[derive(Subcommand)]
enum PluginsCommands {
    /// List installed plugins — the same metadata `GET /api/plugins` serves
    List,
    /// Validate a .wasm plugin by loading it, then copy it into
    /// <data-dir>/plugins
    Install {
        /// Path to the plugin .wasm file
        path: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load(cli.config.as_deref(), cli.data_dir.as_deref())?;

    // In `mcp` mode stdout is the JSON-RPC channel: logging goes to stderr
    // and nothing is printed to stdout.
    let log_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "remotease=info".into());
    if matches!(cli.command, Some(Commands::Mcp)) {
        tracing_subscriber::fmt()
            .with_env_filter(log_filter)
            .with_writer(std::io::stderr)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(log_filter).init();
    }

    match cli.command.unwrap_or(Commands::Serve) {
        Commands::Serve => {
            if cli.print_token {
                println!("session token: {}", config.session_token);
            } else {
                println!("run with --print-token to show the UI session token");
            }
            serve(config).await
        }
        Commands::Mcp => mcp(config).await,
        Commands::Plugins { command } => plugins(config, command).await,
    }
}

/// The platform stores and capability spine every local process opens
/// the same way: inventory database, secrets store, durable job runner
/// attached to the registry, and the in-tree `vps` app's capabilities
/// registered.
struct Platform {
    inventory: Inventory,
    jobs: Jobs,
    registry: Registry,
    /// Live `ssh.forward` children — drained via `stop_all` at shutdown
    /// so `serve` never orphans a tunnel process.
    forwards: Arc<remotease_platform_caps::ForwardManager>,
    /// The live plugin list `GET /api/plugins` serves — the manager
    /// republishes it on every rescan/consent/revoke.
    plugin_list: Arc<tokio::sync::RwLock<Vec<PluginInfo>>>,
}

/// Open the platform services for `config`'s data dir. Shared by `serve`
/// and by `remotease mcp` when it must run the registry locally (no
/// `serve` answering on the configured bind).
async fn open_platform(config: &Config) -> Result<Platform> {
    let inventory = Inventory::open(&config.data_dir.join("remotease.db"))
        .await
        .context("opening inventory database")?;

    let backends = backends_for(config).context("resolving secrets backend")?;
    // Names only — the passphrase itself is never logged.
    tracing::info!(
        backend = ?backends.iter().map(|b| b.name()).collect::<Vec<_>>(),
        "secrets master key"
    );
    let data_dir = config.data_dir.clone();
    let passphrase = tokio::task::spawn_blocking(move || {
        let refs: Vec<&dyn KeyBackend> = backends.iter().map(|b| b.as_ref()).collect();
        master_key(&data_dir, &refs)
    })
    .await
    .context("master key resolution panicked")?
    .context("resolving secrets master key")?;
    let secrets_dir = config.data_dir.join("secrets");
    let secrets = tokio::task::spawn_blocking(move || SecretStore::open(&secrets_dir, &passphrase))
        .await
        .context("secrets store open panicked")?
        .context("opening secrets store")?;
    let secrets = Arc::new(secrets);

    // Opt-in local telemetry (M8): disabled by default, and disabled
    // means the sink is a no-op that never touches the filesystem — no
    // `telemetry/` dir is even created. Emitted fields are capability
    // names + outcome/state codes only (docs/telemetry.md).
    let telemetry = Arc::new(remotease_core::telemetry::TelemetrySink::new(
        &config.data_dir,
        config.telemetry_enabled,
    ));
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        config.data_dir.join("job-logs"),
    );
    jobs.attach_telemetry(telemetry.clone());
    // Rate limiting defaults ON at the generous platform values
    // (30rps/burst-60 per actor+capability — the UI's 500ms job poll
    // never trips it); `remotease.rate_limit_*` tunes it and
    // `rate_limit_per_sec: 0` opts out entirely.
    let rate_limiter = match config.rate_limit_per_sec {
        Some(rate) if rate <= 0.0 => None,
        rate => Some(RateLimiter::new(
            rate.unwrap_or(DEFAULT_RATE_PER_SEC),
            config.rate_limit_burst.unwrap_or(DEFAULT_BURST),
        )),
    };
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()))
        .with_rate_limit(rate_limiter)
        .with_telemetry(Some(telemetry));
    jobs.attach_registry(registry.clone());
    // `REMOTEASE_HOME` redirects the `sys.*` managed-file root
    // (`~/.remotease/keys/`, `~/.ssh/config.d/`). Needed by tests on every
    // OS: `dirs::home_dir()` only honors env overrides on unix.
    let forwards = remotease_platform_caps::register_with_paths(
        &registry,
        std::env::var_os("REMOTEASE_HOME").map(PathBuf::from),
        Some(config.data_dir.clone()),
        Arc::new(remotease_platform_caps::SystemForwardSpawner),
    );

    // The `vps` app registers natively by default. `REMOTEASE_VPS_AS_PLUGIN=1`
    // skips that registration so the `vps.*` names come from the plugin
    // loaded below (`vps_plugin.wasm` installed under <data-dir>/plugins) —
    // the interface is identical, the implementation runs as wasm.
    let vps_as_plugin = std::env::var("REMOTEASE_VPS_AS_PLUGIN").is_ok_and(|v| v == "1");
    if vps_as_plugin {
        tracing::info!("REMOTEASE_VPS_AS_PLUGIN=1: vps capabilities come from the wasm plugin");
    } else {
        remotease_app_vps::register(&registry);
    }

    // The `marketplace` app registers natively by default.
    // `REMOTEASE_MARKET_AS_PLUGIN=1` skips that registration so the
    // `market.*` names come from the plugin loaded below
    // (`market_plugin.wasm` installed under <data-dir>/plugins) — the
    // interface is identical, the implementation runs as wasm.
    let market_as_plugin = std::env::var("REMOTEASE_MARKET_AS_PLUGIN").is_ok_and(|v| v == "1");
    if market_as_plugin {
        tracing::info!(
            "REMOTEASE_MARKET_AS_PLUGIN=1: marketplace capabilities come from the wasm plugin"
        );
    } else {
        remotease_app_marketplace::register(&registry);
    }

    // The `dev` app registers natively by default.
    // `REMOTEASE_DEV_AS_PLUGIN=1` skips that registration so the
    // `dev.*` names come from the plugin loaded below
    // (`dev_plugin.wasm` installed under <data-dir>/plugins) — the
    // interface is identical, the implementation runs as wasm.
    let dev_as_plugin = std::env::var("REMOTEASE_DEV_AS_PLUGIN").is_ok_and(|v| v == "1");
    if dev_as_plugin {
        tracing::info!("REMOTEASE_DEV_AS_PLUGIN=1: dev capabilities come from the wasm plugin");
    } else {
        remotease_app_dev::register(&registry);
    }

    // The `clis` app registers natively by default.
    // `REMOTEASE_CLIS_AS_PLUGIN=1` skips that registration so the
    // `clis.*` names come from the plugin loaded below
    // (`clis_plugin.wasm` installed under <data-dir>/plugins) — the
    // interface is identical, the implementation runs as wasm.
    let clis_as_plugin = std::env::var("REMOTEASE_CLIS_AS_PLUGIN").is_ok_and(|v| v == "1");
    if clis_as_plugin {
        tracing::info!("REMOTEASE_CLIS_AS_PLUGIN=1: clis capabilities come from the wasm plugin");
    } else {
        remotease_app_clis::register(&registry);
    }

    // Wasm plugins load after native registration — through the consent
    // gate: a plugin with non-empty `required_caps` stays manifest-only
    // until a human approves it (`plugin.consent`). The `plugin.*` admin
    // caps register BEFORE plugin load so no plugin may shadow the trust
    // surface; a bad module logs and skips, never aborts boot.
    let plugins_dir = config.data_dir.join("plugins");
    let plugin_list = Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let plugin_manager = Arc::new(
        remotease_core::plugins::PluginManager::new(
            registry.clone(),
            inventory.clone(),
            Arc::new(jobs.detached()),
            plugins_dir,
            inventory.plugin_consents(),
        )
        .with_live_list(plugin_list.clone()),
    );
    for cap in remotease_platform_caps::plugin_admin::capabilities(plugin_manager.clone()) {
        registry.register(cap);
    }
    let plugins = plugin_manager.load_all().await;
    if vps_as_plugin
        && !plugins
            .iter()
            .any(|p| p.capabilities.iter().any(|c| c == "vps.import"))
    {
        tracing::warn!(
            "REMOTEASE_VPS_AS_PLUGIN=1 but no plugin provides vps.import — \
             install the vps plugin with `remotease plugins install <path>/vps_plugin.wasm`"
        );
    }
    if market_as_plugin
        && !plugins
            .iter()
            .any(|p| p.capabilities.iter().any(|c| c == "market.search"))
    {
        tracing::warn!(
            "REMOTEASE_MARKET_AS_PLUGIN=1 but no plugin provides market.search — \
             install the marketplace plugin with `remotease plugins install <path>/market_plugin.wasm`"
        );
    }
    if dev_as_plugin
        && !plugins
            .iter()
            .any(|p| p.capabilities.iter().any(|c| c == "dev.setup"))
    {
        tracing::warn!(
            "REMOTEASE_DEV_AS_PLUGIN=1 but no plugin provides dev.setup — \
             install the dev plugin with `remotease plugins install <path>/dev_plugin.wasm`"
        );
    }
    if clis_as_plugin
        && !plugins
            .iter()
            .any(|p| p.capabilities.iter().any(|c| c == "clis.list"))
    {
        tracing::warn!(
            "REMOTEASE_CLIS_AS_PLUGIN=1 but no plugin provides clis.list — \
             install the clis plugin with `remotease plugins install <path>/clis_plugin.wasm`"
        );
    }

    Ok(Platform {
        inventory,
        jobs,
        registry,
        forwards,
        plugin_list,
    })
}

/// `remotease serve`: open the platform, run boot-time job recovery,
/// then bind and serve.
async fn serve(config: Config) -> Result<()> {
    if !config.bind.ip().is_loopback() {
        anyhow::bail!(
            "refusing to bind {}: the Remotease API must listen on loopback only",
            config.bind
        );
    }

    let Platform {
        inventory,
        jobs,
        registry,
        forwards,
        plugin_list,
    } = open_platform(&config).await?;
    jobs.resume_pending()
        .await
        .context("resuming pending jobs")?;

    // One McpHttpTransport serves both halves of a remote shell: the web
    // surface resolves `POST /mcp/{token}` against it while the shell
    // manager mints and revokes those tokens on open/close/reap.
    let mcp_transport = remotease_mcp::McpHttpTransport::new(registry.clone(), inventory.clone());
    let shells = remotease_shell::ShellManager::new(
        registry.clone(),
        inventory.clone(),
        jobs.clone(),
        config.data_dir.clone(),
    )
    .with_mcp_transport(mcp_transport.clone(), config.bind);
    let state = AppState::new(registry.clone(), jobs, config.session_token.clone())
        .with_plugins(plugin_list)
        .with_shells(shells)
        .with_mcp_transport(mcp_transport);

    println!("listening on http://{}", config.bind);
    tracing::info!(bind = %config.bind, data_dir = %config.data_dir.display(), "remotease serving");

    remotease_web::serve(state, config.bind, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .context("http server error")?;
    // Drain managed ssh forwards before exit — no hook exists upstream,
    // so the forward children are stopped here rather than orphaned.
    let stopped = forwards.stop_all().await;
    if stopped > 0 {
        tracing::info!(stopped, "stopped ssh forwards");
    }
    tracing::info!("shutdown complete");
    Ok(())
}

/// `remotease mcp`: serve the capability spine over MCP stdio so the
/// CLIs spawned by the agent shell reach the same registry the web API
/// drives.
///
/// When a `serve` answers on this config's bind, the server runs bridged:
/// tool calls forward over serve's loopback API and execute inside its
/// registry — job submissions land in the runner `POST
/// /api/jobs/{id}/approve` gates and `/ws/jobs/{id}` streams, so
/// agent-invoked jobs pass the identical approval gate (spec §7.1). When
/// no `serve` is reachable the server opens the platform locally as a
/// standalone fallback; its job rows are healed by `resume_pending` at
/// the next `serve` boot, which stays the owner of job recovery.
async fn mcp(config: Config) -> Result<()> {
    if !config.bind.ip().is_loopback() {
        anyhow::bail!(
            "refusing to bridge to {}: forwarding the session token over a \
             non-loopback address would leak it — same rule serve() enforces",
            config.bind
        );
    }
    let mut client = remotease_mcp::PlatformClient::new(config.bind, config.session_token.clone());
    if client.probe().await {
        tracing::info!(bind = %config.bind, "bridging MCP stdio to the running serve");
        return remotease_mcp::McpServer::bridged(client)
            .serve_stdio()
            .await;
    }
    tracing::warn!(
        bind = %config.bind,
        "no serve answering after retries — running MCP against a local platform; \
         jobs submitted now land in this process's runner, not serve's"
    );
    let platform = open_platform(&config).await?;
    let forwards = platform.forwards.clone();
    let result = remotease_mcp::McpServer::new(platform.registry, platform.inventory)
        .serve_stdio()
        .await;
    forwards.stop_all().await;
    result
}

/// `remotease plugins list|install`: inspect and add to the plugin
/// directory — local operations that report consent state, so they open
/// the inventory (which holds `plugin_consents`) but nothing else.
async fn plugins(config: Config, command: PluginsCommands) -> Result<()> {
    let plugins_dir = config.data_dir.join("plugins");
    let inventory = Inventory::open(&config.data_dir.join("remotease.db"))
        .await
        .context("opening inventory database")?;
    let consents = inventory.plugin_consents();
    match command {
        PluginsCommands::List => {
            let infos = remotease_core::plugins::scan_dir(&plugins_dir, &consents).await;
            println!("{}", serde_json::to_string_pretty(&infos)?);
            Ok(())
        }
        PluginsCommands::Install { path } => {
            // Names a plugin must never take: every native capability
            // boot registers. Built from the same constructors
            // `open_platform` uses, honoring the same
            // `REMOTEASE_VPS_AS_PLUGIN` swap — under it the vps plugin's
            // own names are loadable, not shadowing.
            let mut reserved: std::collections::HashSet<String> =
                remotease_platform_caps::capabilities()
                    .iter()
                    .map(|cap| cap.name().to_string())
                    .collect();
            let vps_as_plugin = std::env::var("REMOTEASE_VPS_AS_PLUGIN").is_ok_and(|v| v == "1");
            if !vps_as_plugin {
                reserved.extend(
                    remotease_app_vps::capabilities()
                        .iter()
                        .map(|cap| cap.name().to_string()),
                );
            }
            let market_as_plugin =
                std::env::var("REMOTEASE_MARKET_AS_PLUGIN").is_ok_and(|v| v == "1");
            if !market_as_plugin {
                reserved.extend(
                    remotease_app_marketplace::capabilities()
                        .iter()
                        .map(|cap| cap.name().to_string()),
                );
            }
            // Same swap for the dev app — under
            // `REMOTEASE_DEV_AS_PLUGIN` its plugin's own names are
            // loadable, not shadowing.
            let dev_as_plugin = std::env::var("REMOTEASE_DEV_AS_PLUGIN").is_ok_and(|v| v == "1");
            if !dev_as_plugin {
                reserved.extend(
                    remotease_app_dev::capabilities()
                        .iter()
                        .map(|cap| cap.name().to_string()),
                );
            }
            // Same swap for the clis app — under
            // `REMOTEASE_CLIS_AS_PLUGIN` its plugin's own names are
            // loadable, not shadowing.
            let clis_as_plugin = std::env::var("REMOTEASE_CLIS_AS_PLUGIN").is_ok_and(|v| v == "1");
            if !clis_as_plugin {
                reserved.extend(
                    remotease_app_clis::capabilities()
                        .iter()
                        .map(|cap| cap.name().to_string()),
                );
            }
            // The `plugin.*` trust surface is registered at boot, not in
            // `capabilities()` — reserve the names so no plugin may take
            // them.
            reserved.extend(
                remotease_platform_caps::plugin_admin::CAP_NAMES
                    .iter()
                    .map(|name| name.to_string()),
            );
            let info =
                remotease_core::plugins::install(&plugins_dir, &path, &reserved, &consents).await?;
            println!("installed {}", serde_json::to_string(&info)?);
            Ok(())
        }
    }
}

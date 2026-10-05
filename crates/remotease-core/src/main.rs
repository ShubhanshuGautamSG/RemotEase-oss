use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use remotease_core::config::Config;
use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_registry::Registry;
use remotease_secrets::{SecretStore, SecretString};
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
    /// Manifests of the plugins loaded from `<data-dir>/plugins`, served
    /// by `GET /api/plugins`.
    plugins: Vec<PluginInfo>,
}

/// Open the platform services for `config`'s data dir. Shared by `serve`
/// and by `remotease mcp` when it must run the registry locally (no
/// `serve` answering on the configured bind).
async fn open_platform(config: &Config) -> Result<Platform> {
    let inventory = Inventory::open(&config.data_dir.join("remotease.db"))
        .await
        .context("opening inventory database")?;

    let passphrase = secrets_passphrase(&config.data_dir)?;
    let secrets_dir = config.data_dir.join("secrets");
    let secrets = tokio::task::spawn_blocking(move || SecretStore::open(&secrets_dir, &passphrase))
        .await
        .context("secrets store open panicked")?
        .context("opening secrets store")?;
    let secrets = Arc::new(secrets);

    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        config.data_dir.join("job-logs"),
    );
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    // `REMOTEASE_HOME` redirects the `sys.*` managed-file root
    // (`~/.remotease/keys/`, `~/.ssh/config.d/`). Needed by tests on every
    // OS: `dirs::home_dir()` only honors env overrides on unix.
    let forwards = remotease_platform_caps::register_with_home(
        &registry,
        std::env::var_os("REMOTEASE_HOME").map(PathBuf::from),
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

    // Wasm plugins load after native registration: a bad module logs and
    // skips, never aborts boot.
    let plugins_dir = config.data_dir.join("plugins");
    let plugins =
        remotease_core::plugins::load_dir(&registry, &inventory, &jobs, &plugins_dir).await;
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

    Ok(Platform {
        inventory,
        jobs,
        registry,
        forwards,
        plugins,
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
        plugins,
    } = open_platform(&config).await?;
    jobs.resume_pending()
        .await
        .context("resuming pending jobs")?;

    let shells = remotease_shell::ShellManager::new(
        registry.clone(),
        inventory,
        jobs.clone(),
        config.data_dir.clone(),
    );
    let state = AppState::new(registry, jobs, config.session_token.clone())
        .with_plugins(plugins)
        .with_shells(shells);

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
/// directory — local operations, no need to open the data stores.
async fn plugins(config: Config, command: PluginsCommands) -> Result<()> {
    let plugins_dir = config.data_dir.join("plugins");
    match command {
        PluginsCommands::List => {
            let infos = remotease_core::plugins::scan_dir(&plugins_dir).await;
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
            let info = remotease_core::plugins::install(&plugins_dir, &path, &reserved).await?;
            println!("installed {}", serde_json::to_string(&info)?);
            Ok(())
        }
    }
}

/// The secrets store passphrase, persisted as `{data_dir}/secrets.key`
/// (mode 0600) and generated once on first boot — same lifecycle as the
/// session token. M1 stores the key beside the data dir; OS-keychain
/// storage is a post-M1 hardening item (spec §13).
fn secrets_passphrase(data_dir: &Path) -> Result<SecretString> {
    use std::io::Write;

    let path = data_dir.join("secrets.key");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        return Ok(SecretString::from(existing.trim().to_owned()));
    }
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    let key: String = bytes.iter().map(|b| format!("{b:02x}")).collect();

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    f.write_all(key.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 600 {}", path.display()))?;
    }
    Ok(SecretString::from(key))
}

//! The platform stores and capability spine every local process opens
//! the same way: inventory database, secrets store, durable job runner
//! attached to the registry, and the in-tree apps' capabilities
//! registered. Shared by `serve`, `remotease mcp`'s local fallback, and
//! the CLI's `--local` transport.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use remotease_core::config::Config;
use remotease_core::secrets::backends_for;
use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_registry::{DEFAULT_BURST, DEFAULT_RATE_PER_SEC, RateLimiter, Registry};
use remotease_secrets::{KeyBackend, SecretStore, master_key};
use remotease_web::{AppState, PluginInfo};

pub(crate) struct Platform {
    pub(crate) inventory: Inventory,
    pub(crate) jobs: Jobs,
    pub(crate) registry: Registry,
    /// Live `ssh.forward` children — drained via `stop_all` at shutdown
    /// so `serve` never orphans a tunnel process.
    pub(crate) forwards: Arc<remotease_platform_caps::ForwardManager>,
    /// The live plugin list `GET /api/plugins` serves — the manager
    /// republishes it on every rescan/consent/revoke.
    pub(crate) plugin_list: Arc<tokio::sync::RwLock<Vec<PluginInfo>>>,
}

/// Open the platform services for `config`'s data dir.
pub(crate) async fn open_platform(config: &Config) -> Result<Platform> {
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
    if config.job_log_retention_days > 0 {
        // Housekeeping only: finished jobs' log files, never rows/audit.
        let jobs = jobs.detached();
        let max_age =
            std::time::Duration::from_secs(u64::from(config.job_log_retention_days) * 86_400);
        tokio::spawn(async move {
            loop {
                match jobs.prune_logs(max_age).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(removed = n, "pruned old job logs"),
                    Err(e) => tracing::warn!(error = %e, "job log pruning failed"),
                }
                tokio::time::sleep(std::time::Duration::from_secs(86_400)).await;
            }
        });
    }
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

    // The `localvm` app is native-only — its work is spawning and
    // controlling host QEMU processes, which no plugin primitive
    // exposes (see the crate's lib.rs). There is no AS_PLUGIN swap.
    remotease_app_localvm::register(&registry, config.data_dir.clone());

    // The `utilities` app (util.gh_runner.*, etc.) is native-only too — its
    // work is SSH-executing recipes against managed boxes through the
    // registry's own ssh.exec primitive; there is no AS_PLUGIN swap.
    remotease_app_utilities::register(&registry);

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
    // `plugin.publishers` — the trust-root listing the Plugins page's
    // per-catalog-row trust hint reads (public key material only).
    registry.register(
        remotease_platform_caps::plugin_admin::publishers_capability(inventory.publishers()),
    );
    // The plugin distribution surface (M10): browse/install/update from
    // the signed catalog, fetched via the configured index URL and
    // verified under the release key — same admin object, registering
    // before plugin load so no plugin may shadow it.
    let index_client = Arc::new(
        remotease_platform_caps::plugin_registry::PluginIndexClient::new(
            config.plugin_index_url.clone().unwrap_or_else(|| {
                remotease_platform_caps::plugin_registry::DEFAULT_INDEX_URL.to_string()
            }),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?,
    );
    for cap in
        remotease_platform_caps::plugin_registry::capabilities(plugin_manager.clone(), index_client)
    {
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
pub(crate) async fn serve(config: Config) -> Result<()> {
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
    let page_chat = remotease_shell::chat::PageChatManager::new(
        inventory.clone(),
        registry.clone(),
        jobs.clone(),
        mcp_transport.clone(),
        config.bind,
        config.data_dir.clone(),
    );
    #[cfg(target_os = "linux")]
    let page_chat = match (
        remotease_shell::sandbox::supported(),
        std::env::current_exe(),
    ) {
        (true, Ok(exe)) => page_chat.with_sandbox_launcher(exe),
        _ => page_chat,
    };
    let shells = remotease_shell::ShellManager::new(
        registry.clone(),
        inventory.clone(),
        jobs.clone(),
        config.data_dir.clone(),
    )
    .with_mcp_transport(mcp_transport.clone(), config.bind);
    // Operator shells run inside the Landlock filesystem sandbox when the
    // kernel supports it (this binary is the `sandbox-exec` launcher).
    let shells = match std::env::current_exe() {
        Ok(exe) => shells.with_agent_sandbox(exe),
        Err(_) => shells,
    };
    let state = AppState::new(registry.clone(), jobs, config.session_token.clone())
        .with_plugins(plugin_list)
        .with_plugins_dir(config.data_dir.join("plugins"))
        .with_backup_provider({
            let dir = config.data_dir.clone();
            std::sync::Arc::new(move || {
                let dir = dir.clone();
                Box::pin(async move {
                    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
                    let out = tmp.path().join("backup.tar.gz");
                    remotease_core::backup::create(&dir, &out, false)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    tokio::fs::read(&out).await.map_err(|e| e.to_string())
                })
            })
        })
        .with_token_rotator({
            let (path, dir) = (config.config_path.clone(), config.data_dir.clone());
            std::sync::Arc::new(move || {
                remotease_core::config::Config::rotate_session_token(Some(&path), Some(&dir))
                    .map_err(|e| e.to_string())
            })
        })
        .with_shells(shells)
        .with_page_chat(page_chat)
        .with_mcp_transport(mcp_transport)
        .with_passkey_config(remotease_web::passkeys::PasskeyConfig::for_port(
            config.bind.port(),
        ))
        .with_build_info(remotease_web::BuildInfo {
            version: remotease_core::build_info::VERSION.to_string(),
            git_sha: remotease_core::build_info::GIT_SHA.to_string(),
            build_date: remotease_core::build_info::BUILD_DATE.to_string(),
        });

    println!("listening on http://{}", config.bind);
    // Passkeys (approval protection) need a domain origin: WebAuthn refuses
    // IP addresses, so the UI is opened on localhost.
    println!("open the app at http://localhost:{}", config.bind.port());
    tracing::info!(bind = %config.bind, data_dir = %config.data_dir.display(), "remotease serving");

    remotease_web::serve(state, config.bind, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .context("http server error")?;
    // Drain managed ssh forwards before exit — no hook exists upstream,
    // so the forward children are stopped here rather than orphaned.
    // Bounded: a request still opening an IDE tunnel holds the forward
    // lock, and `remotease_web::serve` only waits `SHUTDOWN_GRACE` for
    // requests. The process must exit (releasing the data-dir lock) even if
    // cleanup cannot finish.
    let stopped = within(FORWARD_CLEANUP_LIMIT, forwards.stop_all())
        .await
        .unwrap_or_else(|| {
            tracing::warn!("ssh forward cleanup timed out; exiting anyway");
            0
        });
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
pub(crate) async fn mcp(config: Config) -> Result<()> {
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

/// How long shutdown may spend stopping ssh forwards.
const FORWARD_CLEANUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// `Some(output)` if `fut` finishes within `limit`, else `None`.
async fn within<T>(
    limit: std::time::Duration,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::time::timeout(limit, fut).await.ok()
}

#[cfg(test)]
mod shutdown_limit_tests {
    use super::within;
    use std::time::Duration;

    #[tokio::test]
    async fn within_gives_up_on_a_stuck_future() {
        let started = std::time::Instant::now();
        let out = within(Duration::from_millis(100), std::future::pending::<u32>()).await;
        assert_eq!(out, None);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn within_returns_the_value_when_fast() {
        assert_eq!(within(Duration::from_secs(5), async { 7 }).await, Some(7));
    }
}

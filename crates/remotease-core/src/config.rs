use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rand::RngCore;
use serde::{Deserialize, Serialize};

pub const DEFAULT_BIND: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7480);
const CONFIG_FILE_NAME: &str = "config.json";

#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub bind: SocketAddr,
    pub session_token: String,
    /// The `config.json` this config was loaded from (for rotation).
    pub config_path: PathBuf,
    /// Where the secrets master passphrase lives: `auto` (None —
    /// keychain first, `secrets.key` fallback), `keychain`, or `file`.
    /// `REMOTEASE_SECRETS_BACKEND` overrides the file's `secrets.backend`.
    pub secrets_backend: Option<String>,
    /// Per-(actor, capability) token-bucket refill rate
    /// (`remotease.rate_limit_per_sec` in config.json). Absent → the
    /// platform default (30 rps); `0` or negative disables limiting.
    pub rate_limit_per_sec: Option<f64>,
    /// Bucket capacity (`remotease.rate_limit_burst`). Absent → the
    /// platform default (60).
    pub rate_limit_burst: Option<u32>,
    /// Opt-in local telemetry (`telemetry.enabled` in config.json,
    /// `REMOTEASE_TELEMETRY` env override). Default false: when off, the
    /// sink is a no-op and no `telemetry/` dir is even created. Events
    /// are local-only diagnostics — capability names + outcome codes,
    /// never payloads (docs/telemetry.md).
    pub telemetry_enabled: bool,
    /// Plugin catalog URL (`remotease.plugin_index_url` in config.json).
    /// Absent → the platform default (the repo's latest-release
    /// `plugins-index.json`); self-hosters point it at their own
    /// signed catalog.
    pub plugin_index_url: Option<String>,
    /// Days a finished job's log file is kept (`remotease.job_log_retention_days`;
    /// default 90, `0` keeps logs forever). Job rows and audit are never pruned.
    pub job_log_retention_days: u32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bind: Option<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secrets: Option<SecretsFileConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remotease: Option<RemoteaseFileConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    telemetry: Option<TelemetryFileConfig>,
}

/// Tunables under the config file's `remotease` object
/// (`remotease.rate_limit_per_sec`, `remotease.rate_limit_burst`).
/// Absent values keep the platform defaults — limiting is ON by
/// default; only `rate_limit_per_sec: 0` turns it off.
#[derive(Debug, Default, Serialize, Deserialize)]
struct RemoteaseFileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rate_limit_per_sec: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rate_limit_burst: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin_index_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job_log_retention_days: Option<u32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SecretsFileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backend: Option<String>,
}

/// The config file's `telemetry` object (`telemetry.enabled`). Absent
/// means disabled — telemetry is strictly opt-in.
#[derive(Debug, Default, Serialize, Deserialize)]
struct TelemetryFileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
}

impl Config {
    /// Replace the stored session token with a fresh one and return it.
    /// Same path resolution as [`Config::load`]. A running `serve` keeps
    /// the old token in memory until restarted — the CLI says so.
    pub fn rotate_session_token(
        path: Option<&Path>,
        data_dir_override: Option<&Path>,
    ) -> Result<String> {
        // load() creates the file when missing and settles the path rules.
        Config::load(path, data_dir_override)?;
        let path = path
            .map(Path::to_path_buf)
            .or_else(|| data_dir_override.map(|dir| dir.join(CONFIG_FILE_NAME)))
            .unwrap_or_else(|| default_data_dir().join(CONFIG_FILE_NAME));
        let mut file: FileConfig = serde_json::from_slice(
            &fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))?;
        let token = generate_token();
        file.session_token = Some(token.clone());
        write_file(&path, &file)?;
        Ok(token)
    }

    /// Load configuration from `path` (default: `{data_dir}/config.json` under
    /// the platform data dir, or `{data_dir_override}/config.json` when
    /// `data_dir_override` is given). Missing files are created with defaults
    /// and a freshly generated session token; an existing file is reused
    /// as-is. `data_dir_override` takes precedence over any `data_dir` stored
    /// in the file and over the directory inferred from `path`.
    pub fn load(path: Option<&Path>, data_dir_override: Option<&Path>) -> Result<Config> {
        let path = path
            .map(Path::to_path_buf)
            .or_else(|| data_dir_override.map(|dir| dir.join(CONFIG_FILE_NAME)))
            .unwrap_or_else(|| default_data_dir().join(CONFIG_FILE_NAME));
        let inferred_data_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        let (mut file, existed) = match fs::read(&path) {
            Ok(bytes) => (
                serde_json::from_slice::<FileConfig>(&bytes)
                    .with_context(|| format!("parsing {}", path.display()))?,
                true,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (FileConfig::default(), false),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };

        let mut dirty = !existed;
        if file.bind.is_none() {
            file.bind = Some(DEFAULT_BIND);
            dirty = true;
        }
        if file.session_token.is_none() {
            file.session_token = Some(generate_token());
            dirty = true;
        }

        // The env overrides are effective for this process only — they
        // are never written back into the config file.
        let secrets_backend = std::env::var("REMOTEASE_SECRETS_BACKEND")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .or_else(|| file.secrets.as_ref().and_then(|s| s.backend.clone()));

        // `REMOTEASE_TELEMETRY` accepts the usual boolean spellings
        // (1/true/yes/on, 0/false/no/off); an unrecognized value leaves
        // the file's setting in effect rather than silently disabling it.
        let telemetry_enabled = std::env::var("REMOTEASE_TELEMETRY")
            .ok()
            .and_then(|v| parse_bool(&v))
            .or_else(|| file.telemetry.as_ref().and_then(|t| t.enabled))
            .unwrap_or(false);

        let config = Config {
            data_dir: data_dir_override
                .map(Path::to_path_buf)
                .or_else(|| file.data_dir.clone())
                .unwrap_or(inferred_data_dir),
            bind: file.bind.expect("bind set above"),
            session_token: file.session_token.clone().expect("session_token set above"),
            config_path: path.clone(),
            secrets_backend,
            rate_limit_per_sec: file.remotease.as_ref().and_then(|r| r.rate_limit_per_sec),
            rate_limit_burst: file.remotease.as_ref().and_then(|r| r.rate_limit_burst),
            telemetry_enabled,
            job_log_retention_days: file
                .remotease
                .as_ref()
                .and_then(|r| r.job_log_retention_days)
                .unwrap_or(90),
            plugin_index_url: file
                .remotease
                .as_ref()
                .and_then(|r| r.plugin_index_url.clone()),
        };

        ensure_dir(&config.data_dir)?;
        if dirty {
            write_file(&path, &file)?;
        }
        Ok(config)
    }
}

fn default_data_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".remotease")
}

/// Permissive boolean for env overrides (`REMOTEASE_TELEMETRY`).
/// Returns `None` for anything unrecognized so the file value survives.
fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn ensure_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 700 {}", dir.display()))?;
    }
    Ok(())
}

fn write_file(path: &Path, file: &FileConfig) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(file)?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    f.write_all(json.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 600 {}", path.display()))?;
    }
    Ok(())
}

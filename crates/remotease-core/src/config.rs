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
    /// Where the secrets master passphrase lives: `auto` (None —
    /// keychain first, `secrets.key` fallback), `keychain`, or `file`.
    /// `REMOTEASE_SECRETS_BACKEND` overrides the file's `secrets.backend`.
    pub secrets_backend: Option<String>,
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
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SecretsFileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backend: Option<String>,
}

impl Config {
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

        // The env override is effective for this process only — it is
        // never written back into the config file.
        let secrets_backend = std::env::var("REMOTEASE_SECRETS_BACKEND")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .or_else(|| file.secrets.as_ref().and_then(|s| s.backend.clone()));

        let config = Config {
            data_dir: data_dir_override
                .map(Path::to_path_buf)
                .or_else(|| file.data_dir.clone())
                .unwrap_or(inferred_data_dir),
            bind: file.bind.expect("bind set above"),
            session_token: file.session_token.clone().expect("session_token set above"),
            secrets_backend,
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

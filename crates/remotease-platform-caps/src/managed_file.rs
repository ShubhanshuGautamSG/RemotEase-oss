//! `sys.managed_file.write` / `sys.keyfile.write` — the only filesystem door
//! the platform exposes to callers. Paths are confined to the managed
//! subdirectories `~/.remotease/keys/` (the default root's managed subdir)
//! and `~/.ssh/config.d/`; `..`, absolute paths, `~/` escapes to other
//! roots, and every other path under the allowed roots — platform state
//! (`remotease.db`, `secrets/`) and the user's own ssh files
//! (`authorized_keys`, `config`) — are rejected before any I/O.
//!
//! `sys.keyfile.write` resolves a [`SecretRef`] host-side and writes the
//! material at `~/.remotease/keys/<name>` mode `0o600` — key bytes reach a
//! caller-visible file without ever passing through the caller.

use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use base64::Engine;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use remotease_secrets::{SecretRef, SecretsError};
use serde_json::{Value, json};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn invalid(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::InvalidInput(msg.into())
}

/// The dot-directories under `$HOME` a managed write may land in.
const ALLOWED_ROOTS: [&str; 2] = [".remotease", ".ssh"];
/// The only subdirectories a write may target (with trailing `/`). The
/// rest of each allowed root is off-limits: `~/.remotease/` is the
/// platform data dir (`remotease.db`, `secrets/`, `secrets.key`) and
/// `~/.ssh/` holds user files (`authorized_keys`, `config`, keypairs)
/// that a caller must never clobber.
const MANAGED_SUBDIRS: [&str; 2] = [".remotease/keys/", ".ssh/config.d/"];
/// Root a bare relative path (`keys/k1`) is written under.
const DEFAULT_ROOT: &str = ".remotease";

/// Resolve the capability's effective home directory.
fn home_of(override_home: &Option<PathBuf>) -> Result<PathBuf, CapabilityError> {
    override_home
        .clone()
        .or_else(dirs::home_dir)
        .ok_or_else(|| internal("cannot determine home directory"))
}

/// Map `path` onto a path under `home`, confined to [`MANAGED_SUBDIRS`].
///
/// - Rejects absolute paths, `..` components, the roots themselves, and
///   anything that normalizes outside `~/.remotease/keys/` or
///   `~/.ssh/config.d/`.
/// - `<first>/<rest>` where `<first>` is an allowed root is used verbatim.
/// - `~/<root>/<rest>` requires the explicit root after `~`.
/// - Anything else is placed under `~/.remotease/`.
fn normalize(path: &str, home: &Path) -> Result<PathBuf, CapabilityError> {
    let raw = Path::new(path);
    if raw.is_absolute() {
        return Err(invalid("path must be relative to a managed root"));
    }
    let mut parts: Vec<String> = Vec::new();
    for c in raw.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            // `.` segments are inert; `..` and root/prefix escape confinement.
            Component::CurDir => {}
            _ => return Err(invalid("path must stay inside a managed root")),
        }
    }
    if parts.is_empty() {
        return Err(invalid("empty path"));
    }
    if parts[0] == "~" {
        parts.remove(0);
        // `~/x` must name the managed root explicitly — `~` alone cannot
        // widen the allowlist.
        if !parts
            .first()
            .is_some_and(|p| ALLOWED_ROOTS.contains(&p.as_str()))
        {
            return Err(invalid("path must stay inside ~/.remotease/ or ~/.ssh/"));
        }
    }
    let rel = if ALLOWED_ROOTS.contains(&parts[0].as_str()) {
        parts.join("/")
    } else {
        format!("{DEFAULT_ROOT}/{}", parts.join("/"))
    };
    // A bare `.remotease` or `.ssh` also fails here — it names a directory,
    // not a file under a managed subdir.
    if !MANAGED_SUBDIRS.iter().any(|d| rel.starts_with(d)) {
        return Err(invalid(
            "path must stay inside ~/.remotease/keys/ or ~/.ssh/config.d/",
        ));
    }
    Ok(home.join(rel))
}

/// `mode` accepts octal digits — integer `600` or string `"0600"`/`"0o600"`
/// — capped at `0o777` (no setuid/sticky bits through this door).
fn parse_mode(v: &Value) -> Result<u32, CapabilityError> {
    let parsed = match v {
        Value::String(s) => {
            let s = s.strip_prefix("0o").unwrap_or(s);
            u32::from_str_radix(s, 8).ok()
        }
        Value::Number(n) => n
            .as_u64()
            .and_then(|n| u32::from_str_radix(&n.to_string(), 8).ok()),
        _ => None,
    };
    match parsed {
        Some(m) if m <= 0o777 => Ok(m),
        _ => Err(invalid(
            "mode must be octal permission bits, e.g. \"0600\" or 600",
        )),
    }
}

/// A key filename: `[A-Za-z0-9._-]` plus `-` for everything else — never a
/// path separator, never empty.
fn file_name(raw: &str) -> Result<String, CapabilityError> {
    let safe: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(128)
        .collect();
    // A dot-only name (`.`, `..`, `…`) resolves to a directory, not a file.
    if safe.is_empty() || safe.chars().all(|c| c == '.') {
        return Err(invalid("name yields no usable file name"));
    }
    Ok(safe)
}

#[cfg(unix)]
fn create_dir_private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn create_dir_private(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

#[cfg(unix)]
fn write_with_mode(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    // `.mode` applies only on create; tighten a pre-existing loose file.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_with_mode(path: &Path, bytes: &[u8], _mode: u32) -> std::io::Result<()> {
    // POSIX modes don't exist here; the file lands with default ACLs.
    std::fs::write(path, bytes)
}

/// Create the managed dir if needed, then verify neither it nor `target`
/// is a symlink — the path checks in `normalize`/`file_name` would be
/// silently widened by a planted link (writes would follow it out of the
/// managed subdir). Runs inside the blocking write closure.
fn write_managed(path: &Path, bytes: &[u8], mode: u32) -> Result<(), CapabilityError> {
    if let Some(dir) = path.parent() {
        create_dir_private(dir).map_err(|e| internal(format!("mkdir {dir:?}: {e}")))?;
        if std::fs::symlink_metadata(dir)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(invalid(format!(
                "refusing to write inside symlinked directory {dir:?}"
            )));
        }
    }
    if std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(invalid(format!(
            "refusing to write through symlink {path:?}"
        )));
    }
    write_with_mode(path, bytes, mode).map_err(|e| internal(format!("write {path:?}: {e}")))
}

/// `sys.managed_file.write{path, content_b64, mode} → {path}` — write
/// `content_b64` under a managed root with `mode` permission bits.
pub struct ManagedFileWriteCapability {
    home: Option<PathBuf>,
}

impl ManagedFileWriteCapability {
    pub fn new(home: Option<PathBuf>) -> Self {
        Self { home }
    }
}

#[async_trait]
impl Capability for ManagedFileWriteCapability {
    fn name(&self) -> &'static str {
        "sys.managed_file.write"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative path inside ~/.remotease/keys/ or ~/.ssh/config.d/; bare paths land under ~/.remotease/"
                    },
                    "content_b64": { "type": "string" },
                    "mode": {
                        "type": ["integer", "string"],
                        "description": "Octal permission bits, e.g. \"0600\" or 600"
                    }
                },
                "required": ["path", "content_b64", "mode"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let path = input["path"]
            .as_str()
            .ok_or_else(|| invalid("path must be a string"))?
            .to_string();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(
                input["content_b64"]
                    .as_str()
                    .ok_or_else(|| invalid("content_b64 must be a string"))?,
            )
            .map_err(|e| invalid(format!("content_b64: {e}")))?;
        let mode = parse_mode(&input["mode"])?;
        let target = normalize(&path, &home_of(&self.home)?)?;
        let written = target.clone();

        tokio::task::spawn_blocking(move || write_managed(&target, &bytes, mode))
            .await
            .map_err(|e| internal(format!("file write panicked: {e}")))??;

        Ok(json!({ "path": written.display().to_string() }))
    }
}

/// `sys.keyfile.write{secret_ref, name} → {path}` — resolve `secret_ref`
/// host-side and write the material at `~/.remotease/keys/<name>` mode
/// `0o600`. Key bytes never pass through the caller. Only `ssh_key:*`
/// refs resolve — a `password:*`/`token:*` secret must never land in a
/// caller-readable file.
pub struct KeyfileWriteCapability {
    home: Option<PathBuf>,
}

impl KeyfileWriteCapability {
    pub fn new(home: Option<PathBuf>) -> Self {
        Self { home }
    }
}

#[async_trait]
impl Capability for KeyfileWriteCapability {
    fn name(&self) -> &'static str {
        "sys.keyfile.write"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "secret_ref": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["secret_ref", "name"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let secret_ref = SecretRef(
            input["secret_ref"]
                .as_str()
                .ok_or_else(|| invalid("secret_ref must be a string"))?
                .to_string(),
        );
        if !secret_ref.0.starts_with("ssh_key:") {
            return Err(CapabilityError::PermissionDenied(
                "sys.keyfile.write only resolves ssh_key secrets".to_string(),
            ));
        }
        let name = file_name(
            input["name"]
                .as_str()
                .ok_or_else(|| invalid("name must be a string"))?,
        )?;
        let target = home_of(&self.home)?
            .join(".remotease")
            .join("keys")
            .join(&name);
        let written = target.clone();

        // This crate is a `resolver` consumer — the material moves from the
        // store to the file without ever entering the capability's output.
        let material = ctx.secrets.resolve(&secret_ref).map_err(|e| match e {
            SecretsError::NotFound(_) => CapabilityError::NotFound(format!("secret {secret_ref}")),
            other => internal(format!("could not resolve secret ref: {other}")),
        })?;

        tokio::task::spawn_blocking(move || write_managed(&target, &material, 0o600))
            .await
            .map_err(|e| internal(format!("keyfile write panicked: {e}")))??;

        Ok(json!({ "path": written.display().to_string() }))
    }
}

//! Pure input validation, the embedded setup recipe, and the
//! `util_gh_runner` app_kv record shape. No registry/filesystem/network/
//! process access — all side effects live in the capability shells
//! (Tasks 6–8). The record is persisted by those shells directly through
//! `ctx.inventory.kv(KV_SCOPE)`, the same path the native `localvm` app
//! uses; there is no dedicated inventory capability for it.

use remotease_recipes::Recipe;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `app_kv` scope owning this app's runner records. Dedicated scope keeps
/// per-app isolation, same convention as `localvm`'s `"localvm"` scope.
pub const KV_SCOPE: &str = "util_gh_runner";

/// Record key for a runner: one box may host several named runners.
pub fn kv_key(vps_id: i64, name: &str) -> String {
    format!("vps:{vps_id}:{name}")
}

#[derive(Debug)]
pub enum CoreError {
    InvalidInput(String),
    NotFound(String),
    Internal(String),
}

impl CoreError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidInput(msg.into())
    }
    pub fn notfound(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
}

/// `^[a-z0-9][a-z0-9-]{0,31}$` — reused from `localvm`'s naming rule. The
/// name becomes a systemd unit-name suffix, a filesystem path segment, and
/// an app_kv key segment, so the same tight charset applies.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// Parsed, validated `util.gh_runner.setup` input. `token` is held only in
/// memory (never sealed, logged, or persisted — audit stores only the input
/// hash); it reaches the box solely through the recipe's `secret_vars`
/// interpolation into the `ssh.exec` command.
#[derive(Debug, Clone)]
pub struct SetupInput {
    pub vps_id: i64,
    pub repo_url: String,
    pub token: String,
    pub name: String,
    pub labels: String,
    pub dry_run: bool,
}

/// Placeholder arch for a dry-run preview — never touches the box to
/// resolve a real one, same precedent as vps.harden's DRY_RUN_PUBKEY.
pub const DRY_RUN_ARCH: &str = "x86_64";

pub fn setup_input(input: &Value) -> Result<SetupInput, CoreError> {
    let vps_id = input["vps_id"]
        .as_i64()
        .ok_or_else(|| CoreError::invalid("vps_id must be an integer"))?;
    if vps_id <= 0 {
        return Err(CoreError::invalid("vps_id must be positive"));
    }
    let repo_url = input["repo_url"]
        .as_str()
        .ok_or_else(|| CoreError::invalid("repo_url must be a string"))?
        .to_string();
    // A GitHub repo or org URL; rejects anything else so the recipe can't be
    // pointed at an arbitrary host. (Enterprise GHES is out of scope for v1.)
    if !repo_url.starts_with("https://github.com/") || repo_url.len() <= "https://github.com/".len()
    {
        return Err(CoreError::invalid(
            "repo_url must be an https://github.com/<owner>[/<repo>] URL",
        ));
    }
    let token = input["token"]
        .as_str()
        .ok_or_else(|| CoreError::invalid("token must be a string"))?
        .to_string();
    if token.trim().is_empty() {
        return Err(CoreError::invalid("token must not be empty"));
    }
    let name = input["name"].as_str().unwrap_or("default").to_string();
    if !valid_name(&name) {
        return Err(CoreError::invalid(format!(
            "invalid name {name:?} — expected ^[a-z0-9][a-z0-9-]{{0,31}}$"
        )));
    }
    let labels = input["labels"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("self-hosted")
        .to_string();
    let dry_run = input["dry_run"].as_bool().unwrap_or(false);
    Ok(SetupInput {
        vps_id,
        repo_url,
        token,
        name,
        labels,
        dry_run,
    })
}

/// One runner install on a managed box — the app_kv record. Carries no
/// secret material. `work_dir`/`service_name` are stored (not recomputed)
/// so `status`/`remove` act on exactly what `setup` created.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GhRunnerRecord {
    pub vps_id: i64,
    pub name: String,
    pub repo_url: String,
    pub labels: String,
    pub runner_version: String,
    pub work_dir: String,
    pub service_name: String,
    /// Unix seconds.
    pub installed_at: i64,
    /// `"installed"` today.
    pub status: String,
}

const GH_RUNNER_SETUP_YML: &[u8] = include_bytes!("../recipes/gh-runner-setup.yml");

/// Parse the embedded setup recipe. A load failure is internal: the document
/// is compile-time data.
pub fn gh_runner_setup_recipe() -> Result<Recipe, CoreError> {
    Recipe::load(GH_RUNNER_SETUP_YML)
        .map_err(|e| CoreError::internal(format!("embedded recipe unreadable: {e}")))
}

/// A pinned GitHub Actions runner release asset. Bumped deliberately (new
/// version + sha256), never resolved as "latest" — same discipline as
/// `localvm`'s image catalog.
#[derive(Debug, Clone, Copy)]
pub struct RunnerRelease {
    pub version: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
}

pub const RUNNER_VERSION: &str = "2.338.1";

/// Resolve the runner asset for a host's `uname -m`. GitHub ships `x64` and
/// `arm64` assets; map the common `uname -m` spellings onto them.
pub fn runner_release(uname_m: &str) -> Result<RunnerRelease, CoreError> {
    match uname_m.trim() {
        "x86_64" | "amd64" | "x64" => Ok(RunnerRelease {
            version: RUNNER_VERSION,
            url: "https://github.com/actions/runner/releases/download/v2.338.1/actions-runner-linux-x64-2.338.1.tar.gz",
            sha256: "08e9ccb3604d2462c24b5e33604dc30810296ca15cc65f23cffd4317eb144c37",
        }),
        "aarch64" | "arm64" => Ok(RunnerRelease {
            version: RUNNER_VERSION,
            url: "https://github.com/actions/runner/releases/download/v2.338.1/actions-runner-linux-arm64-2.338.1.tar.gz",
            sha256: "475e0c149fd3b611610127b9664ba5bacf5c6928795cc448ab520bb5f324bede",
        }),
        other => Err(CoreError::invalid(format!(
            "unsupported runner arch {other:?} — only linux x86_64 and aarch64 are supported"
        ))),
    }
}

/// Parsed, validated `util.gh_runner.remove` input. `token` is held only in
/// memory — same discipline as `SetupInput::token`.
#[derive(Debug, Clone)]
pub struct RemoveInput {
    pub vps_id: i64,
    pub name: String,
    pub token: String,
    pub dry_run: bool,
}

pub fn remove_input(input: &Value) -> Result<RemoveInput, CoreError> {
    let vps_id = input["vps_id"]
        .as_i64()
        .ok_or_else(|| CoreError::invalid("vps_id must be an integer"))?;
    let name = input["name"]
        .as_str()
        .ok_or_else(|| CoreError::invalid("name must be a string"))?
        .to_string();
    if !valid_name(&name) {
        return Err(CoreError::invalid(format!(
            "invalid name {name:?} — expected ^[a-z0-9][a-z0-9-]{{0,31}}$"
        )));
    }
    let token = input["token"]
        .as_str()
        .ok_or_else(|| CoreError::invalid("token must be a string"))?
        .to_string();
    if token.trim().is_empty() {
        return Err(CoreError::invalid("token must not be empty"));
    }
    let dry_run = input["dry_run"].as_bool().unwrap_or(false);
    Ok(RemoveInput {
        vps_id,
        name,
        token,
        dry_run,
    })
}

const GH_RUNNER_REMOVE_YML: &[u8] = include_bytes!("../recipes/gh-runner-remove.yml");

/// Parse the embedded remove recipe. A load failure is internal: the
/// document is compile-time data.
pub fn gh_runner_remove_recipe() -> Result<Recipe, CoreError> {
    Recipe::load(GH_RUNNER_REMOVE_YML)
        .map_err(|e| CoreError::internal(format!("embedded recipe unreadable: {e}")))
}

/// Is `s` safe to interpolate as a systemd unit name in a shell command?
///
/// `GhRunnerRecord::service_name` is persisted data (set once at `setup`
/// time from a trusted template, e.g. `actions.runner.acme-widgets.default`)
/// but `status`/`remove` read it back out of app_kv and splice it into
/// `systemctl`/`journalctl` commands, so a corrupted or tampered record must
/// not be able to smuggle shell metacharacters through. Restrict to the
/// charset systemd unit names actually use — alphanumeric, `.`, `-`, `_` —
/// non-empty and bounded, which also excludes whitespace and control
/// characters (including newlines) by construction.
pub(crate) fn is_valid_service_unit_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

// `is_valid_service_unit_name` is `pub(crate)`, so it's unreachable from the
// `tests/` integration-test binaries (each is its own crate) — hence the
// inline module here, the one deviation from this crate's otherwise
// all-integration-tests convention.
#[cfg(test)]
mod tests {
    use super::is_valid_service_unit_name;

    #[test]
    fn accepts_the_generated_form() {
        assert!(is_valid_service_unit_name(
            "actions.runner.acme-widgets.default"
        ));
    }

    #[test]
    fn rejects_shell_metacharacters() {
        assert!(!is_valid_service_unit_name(
            "actions.runner.default;touch /tmp/pwned"
        ));
    }

    #[test]
    fn rejects_newlines() {
        assert!(!is_valid_service_unit_name(
            "actions.runner.default\nrm -rf /"
        ));
    }

    #[test]
    fn rejects_empty() {
        assert!(!is_valid_service_unit_name(""));
    }
}

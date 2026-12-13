//! Pure input validation, the embedded recipe, and the pinned `gh` release
//! for `util.github.*`. No side effects.

use remotease_recipes::Recipe;
use serde_json::Value;

use crate::core::CoreError;

/// The recipe step that receives the token on stdin.
pub const LOGIN_STEP: &str = "login";
/// The optional step, dropped when no identity was given.
pub const IDENTITY_STEP: &str = "git_identity";

const GH_VERSION: &str = "2.106.0";

/// One pinned `gh` tarball. `dir` is the directory it unpacks to.
#[derive(Debug, Clone, Copy)]
pub struct GhRelease {
    pub url: &'static str,
    pub sha256: &'static str,
    pub dir: &'static str,
}

/// The pinned `gh` build for a box's `uname -sm`. Checksums are from the
/// release's `gh_2.106.0_checksums.txt`; bump version and both together.
pub fn gh_release(uname: &str) -> Result<GhRelease, CoreError> {
    match uname.trim() {
        "Linux x86_64" => Ok(GhRelease {
            url: "https://github.com/cli/cli/releases/download/v2.106.0/gh_2.106.0_linux_amd64.tar.gz",
            sha256: "a476449fa9625413c54a3734eded62e9e480e49f421ff08e7f3b3879c059a033",
            dir: "gh_2.106.0_linux_amd64",
        }),
        "Linux aarch64" | "Linux arm64" => Ok(GhRelease {
            url: "https://github.com/cli/cli/releases/download/v2.106.0/gh_2.106.0_linux_arm64.tar.gz",
            sha256: "5e8a0c51e1a8345f36bd0b8bb88604b6a5388df16f3ab3e3b9b6d794fa223a67",
            dir: "gh_2.106.0_linux_arm64",
        }),
        other => Err(CoreError::invalid(format!(
            "GitHub setup supports Linux x86_64 and arm64 boxes; this one reports {other:?}"
        ))),
    }
}

/// The version [`gh_release`] installs.
pub fn pinned_version() -> &'static str {
    GH_VERSION
}

/// Parsed `util.github.setup` input. `token` is held in memory only.
#[derive(Clone)]
pub struct GithubSetupInput {
    pub vps_id: i64,
    pub token: String,
    /// `(user.name, user.email)` for commits.
    pub identity: Option<(String, String)>,
    pub dry_run: bool,
}

pub fn github_setup_input(input: &Value) -> Result<GithubSetupInput, CoreError> {
    let vps_id = input["vps_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| CoreError::invalid("vps_id must be a positive integer"))?;
    let token = input["token"]
        .as_str()
        .ok_or_else(|| CoreError::invalid("token must be a string"))?
        .trim()
        .to_string();
    if token.is_empty() || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CoreError::invalid(
            "token must be a single GitHub access token",
        ));
    }
    let field = |key: &str| -> Result<Option<String>, CoreError> {
        let value = input[key].as_str().unwrap_or_default().trim();
        if value.chars().any(char::is_control) {
            return Err(CoreError::invalid(format!("{key} must be a single line")));
        }
        Ok((!value.is_empty()).then(|| value.to_string()))
    };
    let identity = match (field("git_name")?, field("git_email")?) {
        (Some(name), Some(email)) => Some((name, email)),
        (None, None) => None,
        _ => {
            return Err(CoreError::invalid(
                "give both git_name and git_email, or neither",
            ));
        }
    };
    Ok(GithubSetupInput {
        vps_id,
        token,
        identity,
        dry_run: input["dry_run"].as_bool().unwrap_or(false),
    })
}

pub fn github_setup_recipe() -> Result<Recipe, CoreError> {
    Recipe::load(include_bytes!("../recipes/github-setup.yml"))
        .map_err(|e| CoreError::internal(format!("embedded github-setup recipe: {e}")))
}

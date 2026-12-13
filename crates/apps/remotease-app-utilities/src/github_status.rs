//! `util.github.status{vps_id}` — a live, read-only check of the box's
//! GitHub access for its SSH login user. Nothing is stored.

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

/// One round trip printing `key=value` lines. It always exits 0: "not set
/// up" is an answer, not a failure.
const PROBE: &str = r#"export PATH="$HOME/.local/bin:$PATH"
if command -v gh >/dev/null 2>&1; then
  echo gh=1
  if gh auth status --hostname github.com >/dev/null 2>&1; then
    echo auth=1
    echo "account=$(gh api user --jq .login 2>/dev/null)"
  fi
fi
if git config --global --get-all credential.https://github.com.helper 2>/dev/null | grep -q 'gh auth git-credential'; then
  echo helper=1
fi
true"#;

pub struct GithubStatusCapability;

#[async_trait]
impl Capability for GithubStatusCapability {
    fn name(&self) -> &str {
        "util.github.status"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "description": "Check whether a managed box's SSH user has gh installed, is signed in to GitHub, and has git using gh's credentials.",
                "properties": { "vps_id": { "type": "integer" } },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "gh_installed": { "type": "boolean" },
                    "authenticated": { "type": "boolean" },
                    "account": { "type": ["string", "null"] },
                    "git_configured": { "type": "boolean" }
                },
                "required": ["gh_installed", "authenticated", "git_configured"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = input["vps_id"]
            .as_i64()
            .ok_or_else(|| CapabilityError::InvalidInput("vps_id must be an integer".into()))?;
        let out = ctx
            .registry
            .invoke_nested(ctx, "ssh.exec", json!({ "vps_id": vps_id, "cmd": PROBE }))
            .await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(CapabilityError::Internal(format!(
                "GitHub status check failed: {}",
                remotease_recipes::clip(out["stderr"].as_str().unwrap_or_default())
            )));
        }
        let stdout = out["stdout"].as_str().unwrap_or_default();
        let has = |line: &str| stdout.lines().any(|l| l == line);
        let account = stdout
            .lines()
            .find_map(|l| l.strip_prefix("account="))
            .filter(|a| !a.is_empty());
        Ok(json!({
            "gh_installed": has("gh=1"),
            "authenticated": has("auth=1"),
            "account": account,
            "git_configured": has("helper=1"),
        }))
    }
}

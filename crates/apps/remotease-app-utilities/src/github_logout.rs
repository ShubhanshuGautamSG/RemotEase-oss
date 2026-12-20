//! `util.github.logout{vps_id}` — sign the box's SSH user out of GitHub
//! (`gh auth logout`) and stop git using gh's credentials. Human-only: an
//! agent must not be able to cut a box off from its repositories.

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

/// Exits 0 whether or not it was signed in — "already signed out" is the
/// state the caller asked for.
const LOGOUT: &str = r#"export PATH="$HOME/.local/bin:$PATH"
if command -v gh >/dev/null 2>&1; then
  gh auth logout --hostname github.com >/dev/null 2>&1 || true
fi
git config --global --unset-all credential.https://github.com.helper 2>/dev/null || true
git config --global --unset-all credential.https://gist.github.com.helper 2>/dev/null || true
true"#;

pub struct GithubLogoutCapability;

#[async_trait]
impl Capability for GithubLogoutCapability {
    fn name(&self) -> &str {
        "util.github.logout"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "description": "Sign a managed box's SSH user out of GitHub: gh auth logout, and git stops using gh's credentials. Human only.",
                "properties": { "vps_id": { "type": "integer" } },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": { "signed_out": { "type": "boolean" } },
                "required": ["signed_out"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            human_only: true,
            ..CapabilityFlags::default()
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = input["vps_id"]
            .as_i64()
            .ok_or_else(|| CapabilityError::InvalidInput("vps_id must be an integer".into()))?;
        let out = ctx
            .registry
            .invoke_nested(ctx, "ssh.exec", json!({ "vps_id": vps_id, "cmd": LOGOUT }))
            .await?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(CapabilityError::Internal(format!(
                "GitHub sign-out failed: {}",
                remotease_recipes::clip(out["stderr"].as_str().unwrap_or_default())
            )));
        }
        Ok(json!({ "signed_out": true }))
    }
}

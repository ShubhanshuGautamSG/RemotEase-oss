//! `vps.list_users` — the OS users a Fleet/Dev/Terminal "as user" picker
//! offers for a box, discovered via `getent passwd` over `ssh.exec` and
//! filtered to real login users ([`core::parse_passwd`]).

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core::{self, CoreError};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn cerr(e: CoreError) -> CapabilityError {
    match e {
        CoreError::InvalidInput(m) => CapabilityError::InvalidInput(m),
        CoreError::NotFound(m) => CapabilityError::NotFound(m),
        CoreError::Internal(m) => CapabilityError::Internal(m),
    }
}

async fn cap(ctx: &CallCtx, name: &str, input: Value) -> Result<Value, CapabilityError> {
    ctx.registry.invoke_nested(ctx, name, input).await
}

/// `vps.list_users{vps_id} → {users: [{name, home}]}`.
pub struct ListUsersCapability;

#[async_trait]
impl Capability for ListUsersCapability {
    fn name(&self) -> &'static str {
        "vps.list_users"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::list_users();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: false,
            human_only: false,
            long_running: false,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = core::vps_id(&input).map_err(cerr)?;
        let row = cap(ctx, "inventory.vps.get", json!({ "id": vps_id })).await?;
        let ssh_user = row["ssh_user"]
            .as_str()
            .ok_or_else(|| internal("inventory.vps.get reply missing ssh_user"))?;

        let out = cap(
            ctx,
            "ssh.exec",
            json!({ "vps_id": vps_id, "cmd": "getent passwd" }),
        )
        .await?;
        let stdout = out["stdout"]
            .as_str()
            .ok_or_else(|| internal("ssh.exec reply missing stdout"))?;

        let users = core::parse_passwd(stdout, ssh_user);
        Ok(json!({
            "users": users
                .into_iter()
                .map(|u| json!({ "name": u.name, "home": u.home }))
                .collect::<Vec<_>>(),
        }))
    }
}

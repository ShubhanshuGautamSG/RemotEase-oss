//! `vps.user_credentials.add/list/remove` — manage per-OS-user SSH
//! credentials for a box. `add` seals material via `secrets.put` (the
//! same flow `vps.import` uses for the box-level credential) before
//! storing the ref under `inventory.vps_user_credentials.put`. `list`
//! never echoes ref strings or material — only `{os_user, kind}`.

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core;

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

async fn cap(ctx: &CallCtx, name: &str, input: Value) -> Result<Value, CapabilityError> {
    ctx.registry.invoke_nested(ctx, name, input).await
}

fn vps_id(input: &Value) -> Result<i64, CapabilityError> {
    input["vps_id"]
        .as_i64()
        .ok_or_else(|| CapabilityError::InvalidInput("vps_id must be an integer".to_string()))
}

fn os_user(input: &Value) -> Result<&str, CapabilityError> {
    input["os_user"]
        .as_str()
        .ok_or_else(|| CapabilityError::InvalidInput("os_user must be a string".to_string()))
}

/// `vps.user_credentials.add{vps_id, os_user, kind, value, passphrase?}
/// → {os_user, kind}`.
pub struct UserCredentialsAddCapability;

#[async_trait]
impl Capability for UserCredentialsAddCapability {
    fn name(&self) -> &'static str {
        "vps.user_credentials.add"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::user_credentials_add();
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
        let vps_id = vps_id(&input)?;
        let user = os_user(&input)?.to_string();
        let kind = input["kind"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("kind must be a string".to_string()))?
            .to_string();
        let value = input["value"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("value must be a string".to_string()))?
            .to_string();

        let mut put_input = json!({ "kind": kind, "value": value });
        if let Some(p) = input.get("passphrase").and_then(Value::as_str) {
            put_input["passphrase"] = json!(p);
        }
        let put = cap(ctx, "secrets.put", put_input).await?;
        let secret_ref = put["ref"]
            .as_str()
            .ok_or_else(|| internal("secrets.put reply missing ref"))?;

        let mut creds_input = json!({ "vps_id": vps_id, "os_user": user });
        if kind == "key" {
            creds_input["key_ref"] = json!(secret_ref);
        } else {
            creds_input["password_ref"] = json!(secret_ref);
        }
        cap(ctx, "inventory.vps_user_credentials.put", creds_input).await?;

        Ok(json!({ "os_user": user, "kind": kind }))
    }
}

/// `vps.user_credentials.list{vps_id} → {credentials: [{os_user, kind}]}`.
pub struct UserCredentialsListCapability;

#[async_trait]
impl Capability for UserCredentialsListCapability {
    fn name(&self) -> &'static str {
        "vps.user_credentials.list"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::user_credentials_list();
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
        let vps_id = vps_id(&input)?;
        let out = cap(
            ctx,
            "inventory.vps_user_credentials.list",
            json!({ "vps_id": vps_id }),
        )
        .await?;
        let rows = out["credentials"]
            .as_array()
            .ok_or_else(|| internal("inventory.vps_user_credentials.list reply missing array"))?;
        let credentials: Vec<Value> = rows
            .iter()
            .map(|row| {
                let kind = if row["key_ref"].is_string() {
                    "key"
                } else {
                    "password"
                };
                json!({ "os_user": row["os_user"], "kind": kind })
            })
            .collect();
        Ok(json!({ "credentials": credentials }))
    }
}

/// `vps.user_credentials.remove{vps_id, os_user} → {}`.
pub struct UserCredentialsRemoveCapability;

#[async_trait]
impl Capability for UserCredentialsRemoveCapability {
    fn name(&self) -> &'static str {
        "vps.user_credentials.remove"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::user_credentials_remove();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: true,
            human_only: false,
            long_running: false,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = vps_id(&input)?;
        let user = os_user(&input)?.to_string();
        cap(
            ctx,
            "inventory.vps_user_credentials.remove",
            json!({ "vps_id": vps_id, "os_user": user }),
        )
        .await?;
        Ok(json!({}))
    }
}

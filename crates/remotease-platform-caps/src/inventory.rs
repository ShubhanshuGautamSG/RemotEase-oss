//! `inventory.vps.*` — the VPS-table primitives (`get`/`add`/`set_status`/
//! `set_credentials`/`set_host_key`) as registry capabilities. Rows carry
//! opaque refs only; secret material never appears here.

use std::net::IpAddr;

use async_trait::async_trait;
use remotease_inventory::{InventoryError, NewVps, Vps, VpsStatus};
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use remotease_secrets::SecretRef;
use serde_json::{Value, json};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

fn inventory_err(e: InventoryError, vps_id: i64) -> CapabilityError {
    match e {
        InventoryError::NotFound(_) => CapabilityError::NotFound(format!("vps {vps_id}")),
        other => internal(other.to_string()),
    }
}

/// JSON view of an inventory row — refs only; `Vps` never carries material.
/// Lives in this crate (moved from `remotease-app-vps`) so the `inventory.vps.*`
/// primitives and the `vps` app share one wire shape.
pub fn vps_json(v: &Vps) -> Value {
    json!({
        "id": v.id,
        "name": v.name,
        "provider": v.provider,
        "ip": v.ip.to_string(),
        "ssh_port": v.ssh_port,
        "ssh_user": v.ssh_user,
        "key_ref": v.key_ref,
        "password_ref": v.password_ref,
        "host_key_fp": v.host_key_fp,
        "external_id": v.external_id,
        "status": v.status,
    })
}

fn id(input: &Value) -> Result<i64, CapabilityError> {
    input["id"]
        .as_i64()
        .ok_or_else(|| CapabilityError::InvalidInput("id must be an integer".to_string()))
}

fn opt_secret_ref(v: Option<&Value>) -> Option<SecretRef> {
    v.and_then(Value::as_str).map(|s| SecretRef(s.to_string()))
}

/// `inventory.vps.list{}` → every row, oldest first, as a bare array of
/// `vps_json` objects. `vps.list` (the app capability) wraps this in its
/// own `{vps: …}` envelope.
pub struct VpsListCapability;

#[async_trait]
impl Capability for VpsListCapability {
    fn name(&self) -> &'static str {
        "inventory.vps.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            output: json!({ "type": "array", "items": { "type": "object" } }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let rows = ctx
            .inventory
            .list_vps()
            .await
            .map_err(|e| internal(e.to_string()))?;
        Ok(Value::Array(rows.iter().map(vps_json).collect()))
    }
}

/// `inventory.vps.get{id}` → the row as JSON (`vps_json` shape).
pub struct VpsGetCapability;

#[async_trait]
impl Capability for VpsGetCapability {
    fn name(&self) -> &'static str {
        "inventory.vps.get"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "id": { "type": "integer" } },
                "required": ["id"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let id = id(&input)?;
        let row = ctx
            .inventory
            .get_vps(id)
            .await
            .map_err(|e| inventory_err(e, id))?;
        Ok(vps_json(&row))
    }
}

/// `inventory.vps.add{…NewVps fields}` → the created row as JSON.
pub struct VpsAddCapability;

#[async_trait]
impl Capability for VpsAddCapability {
    fn name(&self) -> &'static str {
        "inventory.vps.add"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "provider": { "type": ["string", "null"] },
                    "ip": { "type": "string" },
                    "ssh_port": { "type": "integer", "default": 22 },
                    "ssh_user": { "type": "string" },
                    "key_ref": { "type": ["string", "null"] },
                    "password_ref": { "type": ["string", "null"] },
                    "external_id": { "type": ["string", "null"] }
                },
                "required": ["name", "ip", "ssh_user"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let invalid = |m: &str| CapabilityError::InvalidInput(m.to_string());
        let name = input["name"]
            .as_str()
            .ok_or_else(|| invalid("name must be a string"))?
            .to_string();
        let ip: IpAddr = input["ip"]
            .as_str()
            .ok_or_else(|| invalid("ip must be a string"))?
            .parse()
            .map_err(|_| invalid("ip is not a valid address"))?;
        let ssh_port = match input.get("ssh_port") {
            None | Some(Value::Null) => 22,
            Some(v) => v
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(|| invalid("ssh_port out of range"))?,
        };
        let ssh_user = input["ssh_user"]
            .as_str()
            .ok_or_else(|| invalid("ssh_user must be a string"))?
            .to_string();
        let row = ctx
            .inventory
            .add_vps(NewVps {
                name,
                provider: input["provider"].as_str().map(str::to_string),
                ip,
                ssh_port,
                ssh_user,
                key_ref: opt_secret_ref(input.get("key_ref")),
                password_ref: opt_secret_ref(input.get("password_ref")),
                external_id: input["external_id"].as_str().map(str::to_string),
            })
            .await
            .map_err(|e| internal(e.to_string()))?;
        Ok(vps_json(&row))
    }
}

/// `inventory.vps.set_status{id, status}` → the updated row as JSON.
pub struct VpsSetStatusCapability;

#[async_trait]
impl Capability for VpsSetStatusCapability {
    fn name(&self) -> &'static str {
        "inventory.vps.set_status"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "status": {
                        "type": "string",
                        "enum": ["imported", "reachable", "hardening", "hardened", "unreachable", "destroyed"]
                    }
                },
                "required": ["id", "status"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let id = id(&input)?;
        let status: VpsStatus = serde_json::from_value(input["status"].clone())
            .map_err(|e| CapabilityError::InvalidInput(format!("bad status: {e}")))?;
        ctx.inventory
            .set_status(id, status)
            .await
            .map_err(|e| inventory_err(e, id))?;
        let row = ctx
            .inventory
            .get_vps(id)
            .await
            .map_err(|e| inventory_err(e, id))?;
        Ok(vps_json(&row))
    }
}

/// `inventory.vps.set_credentials{id, ssh_user, key_ref?, password_ref?}`
/// → the updated row. Each ref is a patch slot: a string sets it, absent
/// or null clears it — so a caller rotating one credential must re-send
/// the other to keep it.
pub struct VpsSetCredentialsCapability;

#[async_trait]
impl Capability for VpsSetCredentialsCapability {
    fn name(&self) -> &'static str {
        "inventory.vps.set_credentials"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "ssh_user": { "type": "string" },
                    "key_ref": { "type": ["string", "null"] },
                    "password_ref": { "type": ["string", "null"] }
                },
                "required": ["id", "ssh_user"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let id = id(&input)?;
        let ssh_user = input["ssh_user"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("ssh_user must be a string".to_string()))?
            .to_string();
        let key_ref = opt_secret_ref(input.get("key_ref"));
        let password_ref = opt_secret_ref(input.get("password_ref"));
        ctx.inventory
            .set_credentials(id, &ssh_user, key_ref.as_ref(), password_ref.as_ref())
            .await
            .map_err(|e| inventory_err(e, id))?;
        let row = ctx
            .inventory
            .get_vps(id)
            .await
            .map_err(|e| inventory_err(e, id))?;
        Ok(vps_json(&row))
    }
}

/// `inventory.vps.set_host_key{id, fp}` → the updated row. Overwrites the
/// pinned fingerprint — intended for deliberate rotation, never to bypass
/// a mismatch (which [`remotease_ssh::SshPool`] hard-fails on connect).
pub struct VpsSetHostKeyCapability;

#[async_trait]
impl Capability for VpsSetHostKeyCapability {
    fn name(&self) -> &'static str {
        "inventory.vps.set_host_key"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "fp": { "type": "string" }
                },
                "required": ["id", "fp"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let id = id(&input)?;
        let fp = input["fp"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("fp must be a string".to_string()))?
            .to_string();
        ctx.inventory
            .set_host_key(id, &fp)
            .await
            .map_err(|e| inventory_err(e, id))?;
        let row = ctx
            .inventory
            .get_vps(id)
            .await
            .map_err(|e| inventory_err(e, id))?;
        Ok(vps_json(&row))
    }
}

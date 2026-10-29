//! `inventory.vps.*` — the VPS-table primitives (`get`/`add`/`set_status`/
//! `set_credentials`/`set_host_key`) as registry capabilities. Rows carry
//! opaque refs only; secret material never appears here.

use std::net::IpAddr;

use async_trait::async_trait;
use remotease_inventory::{InventoryError, NewVps, Vps, VpsStatus};
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use remotease_secrets::SecretRef;
use serde::{Deserialize, Serialize};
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
        "host_key": v.host_key,
        "external_id": v.external_id,
        "status": v.status,
    })
}

fn id(input: &Value) -> Result<i64, CapabilityError> {
    input["id"]
        .as_i64()
        .ok_or_else(|| CapabilityError::InvalidInput("id must be an integer".to_string()))
}

/// `app_kv` scope that owns the dev app's install records. Dedicated
/// `inventory.dev.*` caps (not generic `kv.*`) keep per-app isolation: a
/// plugin granted `inventory.dev.*` cannot read `plugin:*` or any other
/// app's scope.
const DEV_SCOPE: &str = "dev";

fn dev_key(vps_id: i64) -> String {
    format!("vps:{vps_id}")
}

fn dev_vps_id(input: &Value) -> Result<i64, CapabilityError> {
    let vps_id = input["vps_id"]
        .as_i64()
        .ok_or_else(|| CapabilityError::InvalidInput("vps_id must be an integer".to_string()))?;
    if vps_id <= 0 {
        return Err(CapabilityError::InvalidInput(
            "vps_id must be positive".to_string(),
        ));
    }
    Ok(vps_id)
}

/// One remote-dev install record for a managed box — the `dev` app's state
/// row. Serialized whole-record into `app_kv` scope `dev` under
/// `vps:<vps_id>`. Carries no secret material.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DevInstall {
    pub vps_id: i64,
    /// Install flavor — `"code-server"` today.
    pub flavor: String,
    pub version: String,
    /// The release's directory under `~/.local/lib` on the box — what a
    /// failed *re*install verifies still serves the port before the row
    /// may be preserved. `None` on failed records and rows predating it.
    #[serde(default)]
    pub release_dir: Option<String>,
    pub remote_port: u16,
    pub workspace: Option<String>,
    /// `"installed"` or `"failed"`.
    pub status: String,
    pub installed_at: String,
}

fn dev_install_input(input: &Value) -> Result<DevInstall, CapabilityError> {
    let install: DevInstall = serde_json::from_value(input["install"].clone())
        .map_err(|e| CapabilityError::InvalidInput(format!("bad install record: {e}")))?;
    if install.vps_id <= 0 {
        return Err(CapabilityError::InvalidInput(
            "vps_id must be positive".to_string(),
        ));
    }
    Ok(install)
}

/// `inventory.dev.get{vps_id}` → `{install: DevInstall|null}`.
pub struct DevGetCapability;

#[async_trait]
impl Capability for DevGetCapability {
    fn name(&self) -> &'static str {
        "inventory.dev.get"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "vps_id": { "type": "integer" } },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = dev_vps_id(&input)?;
        let install: Option<DevInstall> = ctx
            .inventory
            .kv(DEV_SCOPE)
            .get(&dev_key(vps_id))
            .await
            .map_err(|e| internal(e.to_string()))?;
        Ok(json!({ "install": install }))
    }
}

/// `inventory.dev.set{install}` → `{install}` — the whole record, stored
/// under `vps:<install.vps_id>`.
pub struct DevSetCapability;

#[async_trait]
impl Capability for DevSetCapability {
    fn name(&self) -> &'static str {
        "inventory.dev.set"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "install": { "type": "object" } },
                "required": ["install"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let install = dev_install_input(&input)?;
        ctx.inventory
            .kv(DEV_SCOPE)
            .set(&dev_key(install.vps_id), &install)
            .await
            .map_err(|e| internal(e.to_string()))?;
        Ok(json!({ "install": install }))
    }
}

/// `inventory.dev.remove{vps_id}` → `{removed: bool}` — removing an absent
/// key is `removed: false`, not an error.
pub struct DevRemoveCapability;

#[async_trait]
impl Capability for DevRemoveCapability {
    fn name(&self) -> &'static str {
        "inventory.dev.remove"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "vps_id": { "type": "integer" } },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = dev_vps_id(&input)?;
        let kv = ctx.inventory.kv(DEV_SCOPE);
        let key = dev_key(vps_id);
        let removed = kv
            .get::<Value>(&key)
            .await
            .map_err(|e| internal(e.to_string()))?
            .is_some();
        if removed {
            kv.delete(&key).await.map_err(|e| internal(e.to_string()))?;
        }
        Ok(json!({ "removed": removed }))
    }
}

/// `inventory.dev.list{}` → `{installs: [DevInstall]}`, ordered by
/// `vps_id`. Only the `dev` scope is read — other apps' kv rows never
/// appear here.
pub struct DevListCapability;

#[async_trait]
impl Capability for DevListCapability {
    fn name(&self) -> &'static str {
        "inventory.dev.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let kv = ctx.inventory.kv(DEV_SCOPE);
        let mut installs = Vec::new();
        for key in kv.list().await.map_err(|e| internal(e.to_string()))? {
            if let Some(install) = kv
                .get::<DevInstall>(&key)
                .await
                .map_err(|e| internal(e.to_string()))?
            {
                installs.push(install);
            }
        }
        installs.sort_by_key(|i| i.vps_id);
        Ok(json!({ "installs": installs }))
    }
}

/// `app_kv` scope that owns the clis app's fleet records — the same
/// dedicated-cap isolation as [`DEV_SCOPE`]: a plugin granted
/// `inventory.clis.*` cannot read `plugin:*` or any other app's scope.
const CLIS_SCOPE: &str = "clis";

fn clis_key(vps_id: i64) -> String {
    format!("vps:{vps_id}")
}

/// One tool observed on a managed box by `clis.list` or a fleet job's
/// re-probe. `version` is null when the binary answers its probe but
/// its version command produced nothing — installed, version unknown.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClisToolState {
    /// Catalog name (`claude-code`, `codex`, `gemini-cli`, `aider`).
    pub name: String,
    pub version: Option<String>,
}

/// One box's last-probed CLI fleet state — the `clis` app's state row.
/// Serialized whole-record into `app_kv` scope `clis` under
/// `vps:<vps_id>`. Carries only tools the probe found installed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClisRecord {
    pub vps_id: i64,
    pub tools: Vec<ClisToolState>,
    /// Unix-seconds text, matching the inventory's other TEXT timestamps.
    pub probed_at: String,
}

fn clis_record_input(input: &Value) -> Result<ClisRecord, CapabilityError> {
    let record: ClisRecord = serde_json::from_value(input["record"].clone())
        .map_err(|e| CapabilityError::InvalidInput(format!("bad record: {e}")))?;
    if record.vps_id <= 0 {
        return Err(CapabilityError::InvalidInput(
            "vps_id must be positive".to_string(),
        ));
    }
    Ok(record)
}

/// `inventory.clis.get{vps_id}` → `{record: ClisRecord|null}`.
pub struct ClisGetCapability;

#[async_trait]
impl Capability for ClisGetCapability {
    fn name(&self) -> &'static str {
        "inventory.clis.get"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "vps_id": { "type": "integer" } },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = dev_vps_id(&input)?;
        let record: Option<ClisRecord> = ctx
            .inventory
            .kv(CLIS_SCOPE)
            .get(&clis_key(vps_id))
            .await
            .map_err(|e| internal(e.to_string()))?;
        Ok(json!({ "record": record }))
    }
}

/// `inventory.clis.set{record}` → `{record}` — the whole record, stored
/// under `vps:<record.vps_id>`.
pub struct ClisSetCapability;

#[async_trait]
impl Capability for ClisSetCapability {
    fn name(&self) -> &'static str {
        "inventory.clis.set"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "record": { "type": "object" } },
                "required": ["record"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let record = clis_record_input(&input)?;
        ctx.inventory
            .kv(CLIS_SCOPE)
            .set(&clis_key(record.vps_id), &record)
            .await
            .map_err(|e| internal(e.to_string()))?;
        Ok(json!({ "record": record }))
    }
}

/// `inventory.clis.merge_tool{vps_id, tool, installed, version}` →
/// `{record}` — one tool's observed state folded into the stored record
/// inside this call (read-modify-write in the cap, not by the caller).
/// A fleet job that parked at an approval gate — or overlapped a sibling
/// install — must never whole-record-write a stale snapshot: this is
/// the post-probe write `clis.install`/`upgrade`/`remove` use.
pub struct ClisMergeToolCapability;

#[async_trait]
impl Capability for ClisMergeToolCapability {
    fn name(&self) -> &'static str {
        "inventory.clis.merge_tool"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "tool": { "type": "string" },
                    "installed": { "type": "boolean" },
                    "version": { "type": ["string", "null"] }
                },
                "required": ["vps_id", "tool", "installed"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = dev_vps_id(&input)?;
        let name = input["tool"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CapabilityError::InvalidInput("tool must be a non-empty string".to_string())
            })?
            .to_string();
        let installed = input["installed"].as_bool().ok_or_else(|| {
            CapabilityError::InvalidInput("installed must be a boolean".to_string())
        })?;
        let version = serde_json::from_value::<Option<String>>(input["version"].clone())
            .map_err(|e| CapabilityError::InvalidInput(format!("bad version: {e}")))?;

        let kv = ctx.inventory.kv(CLIS_SCOPE);
        let key = clis_key(vps_id);
        let mut record: ClisRecord = kv
            .get(&key)
            .await
            .map_err(|e| internal(e.to_string()))?
            .unwrap_or_else(|| ClisRecord {
                vps_id,
                tools: Vec::new(),
                probed_at: String::new(),
            });
        record.tools.retain(|t| t.name != name);
        if installed {
            record.tools.push(ClisToolState { name, version });
            record.tools.sort_by(|a, b| a.name.cmp(&b.name));
        }
        record.probed_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string();
        kv.set(&key, &record)
            .await
            .map_err(|e| internal(e.to_string()))?;
        Ok(json!({ "record": record }))
    }
}

/// `inventory.clis.remove{vps_id}` → `{removed: bool}` — removing an
/// absent key is `removed: false`, not an error.
pub struct ClisRemoveCapability;

#[async_trait]
impl Capability for ClisRemoveCapability {
    fn name(&self) -> &'static str {
        "inventory.clis.remove"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "vps_id": { "type": "integer" } },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = dev_vps_id(&input)?;
        let kv = ctx.inventory.kv(CLIS_SCOPE);
        let key = clis_key(vps_id);
        let removed = kv
            .get::<Value>(&key)
            .await
            .map_err(|e| internal(e.to_string()))?
            .is_some();
        if removed {
            kv.delete(&key).await.map_err(|e| internal(e.to_string()))?;
        }
        Ok(json!({ "removed": removed }))
    }
}

/// `inventory.clis.list{}` → `{records: [ClisRecord]}`, ordered by
/// `vps_id`. Only the `clis` scope is read — other apps' kv rows never
/// appear here.
pub struct ClisListCapability;

#[async_trait]
impl Capability for ClisListCapability {
    fn name(&self) -> &'static str {
        "inventory.clis.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        let kv = ctx.inventory.kv(CLIS_SCOPE);
        let mut records = Vec::new();
        for key in kv.list().await.map_err(|e| internal(e.to_string()))? {
            if let Some(record) = kv
                .get::<ClisRecord>(&key)
                .await
                .map_err(|e| internal(e.to_string()))?
            {
                records.push(record);
            }
        }
        records.sort_by_key(|r| r.vps_id);
        Ok(json!({ "records": records }))
    }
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

/// `inventory.vps.delete{id}` → the deleted row as JSON (so the caller
/// can still read its `key_ref`/`password_ref` to erase the matching
/// secrets afterward).
pub struct VpsDeleteCapability;

#[async_trait]
impl Capability for VpsDeleteCapability {
    fn name(&self) -> &'static str {
        "inventory.vps.delete"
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
            .delete_vps(id)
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

/// `inventory.vps.set_host_key{id, fp, key?}` → the updated row.
/// Overwrites the pinned fingerprint — intended for deliberate rotation,
/// never to bypass a mismatch (which [`remotease_ssh::SshPool`]
/// hard-fails on connect). `key` is the matching OpenSSH public-key
/// line (`<algo> <base64>`) stored for managed known_hosts writes; the
/// pool records it itself on every verified connect, so callers only
/// need it when they already hold verified material.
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
                    "fp": { "type": "string" },
                    "key": {
                        "type": "string",
                        "description": "OpenSSH public key line matching fp (optional)"
                    }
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
        let key = input.get("key").and_then(Value::as_str);
        ctx.inventory
            .set_host_key(id, &fp, key)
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

fn vps_user_credential_json(c: &remotease_inventory::VpsUserCredential) -> Value {
    json!({
        "id": c.id,
        "vps_id": c.vps_id,
        "os_user": c.os_user,
        "key_ref": c.key_ref,
        "password_ref": c.password_ref,
        "created_at": c.created_at,
    })
}

fn user_creds_vps_id(input: &Value) -> Result<i64, CapabilityError> {
    input["vps_id"]
        .as_i64()
        .ok_or_else(|| CapabilityError::InvalidInput("vps_id must be an integer".to_string()))
}

fn os_user(input: &Value) -> Result<&str, CapabilityError> {
    input["os_user"]
        .as_str()
        .ok_or_else(|| CapabilityError::InvalidInput("os_user must be a string".to_string()))
}

/// `inventory.vps_user_credentials.put{vps_id, os_user, key_ref?, password_ref?}`
/// → the upserted row. One of `key_ref`/`password_ref` is expected; the
/// other is cleared (mirrors `inventory.vps.set_credentials`'s patch
/// semantics).
pub struct VpsUserCredentialsPutCapability;

#[async_trait]
impl Capability for VpsUserCredentialsPutCapability {
    fn name(&self) -> &'static str {
        "inventory.vps_user_credentials.put"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "os_user": { "type": "string", "pattern": "^[a-z_][a-z0-9_-]{0,31}$" },
                    "key_ref": { "type": ["string", "null"] },
                    "password_ref": { "type": ["string", "null"] }
                },
                "required": ["vps_id", "os_user"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = user_creds_vps_id(&input)?;
        let user = os_user(&input)?.to_string();
        let key_ref = opt_secret_ref(input.get("key_ref"));
        let password_ref = opt_secret_ref(input.get("password_ref"));
        let cred = ctx
            .inventory
            .put_user_credential(vps_id, &user, key_ref.as_ref(), password_ref.as_ref())
            .await
            .map_err(|e| inventory_err(e, vps_id))?;
        Ok(vps_user_credential_json(&cred))
    }
}

/// `inventory.vps_user_credentials.list{vps_id}` → `{credentials: [...]}`,
/// every per-user credential row for the box, sorted by os_user.
pub struct VpsUserCredentialsListCapability;

#[async_trait]
impl Capability for VpsUserCredentialsListCapability {
    fn name(&self) -> &'static str {
        "inventory.vps_user_credentials.list"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": { "vps_id": { "type": "integer" } },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = user_creds_vps_id(&input)?;
        let rows = ctx
            .inventory
            .list_user_credentials(vps_id)
            .await
            .map_err(|e| inventory_err(e, vps_id))?;
        Ok(json!({
            "credentials": rows.iter().map(vps_user_credential_json).collect::<Vec<_>>(),
        }))
    }
}

/// `inventory.vps_user_credentials.remove{vps_id, os_user}` → `{}`.
pub struct VpsUserCredentialsRemoveCapability;

#[async_trait]
impl Capability for VpsUserCredentialsRemoveCapability {
    fn name(&self) -> &'static str {
        "inventory.vps_user_credentials.remove"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "os_user": { "type": "string", "pattern": "^[a-z_][a-z0-9_-]{0,31}$" }
                },
                "required": ["vps_id", "os_user"],
                "additionalProperties": false
            }),
            output: json!({ "type": "object" }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = user_creds_vps_id(&input)?;
        let user = os_user(&input)?;
        ctx.inventory
            .remove_user_credential(vps_id, user)
            .await
            .map_err(|e| inventory_err(e, vps_id))?;
        Ok(json!({}))
    }
}

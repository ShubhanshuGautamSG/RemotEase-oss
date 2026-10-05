//! `vps.import` and `vps.probe` — the front door of the golden path
//! (spec §7.1). Import brings a box under management with only its root
//! password; probe re-checks reachability and refreshes status + the
//! host-key pin.
//!
//! The password the caller hands `vps.import` is stored under an opaque
//! `password:<ulid>` ref before the inventory row exists; the raw value is
//! never written to the database, never logged, and never returned.
//!
//! Ordering note: the plan lists "probe → put → add_vps", but [`SshPool`]
//! can only connect through an inventory row, so the row (holding the ref)
//! is created first and the probe follows.

use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use remotease_inventory::{InventoryError, NewVps, Vps, VpsStatus};
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use remotease_secrets::{ExposeSecret, SecretKind, SecretString};
use remotease_ssh::SshPool;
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

/// Facts gathered from a live box over SSH. `uname` is the reachability
/// check — it must succeed. Distro id and listening ports are best-effort
/// extras for display; a box without `ss`/`/etc/os-release` still probes fine.
struct ProbeReport {
    uname: String,
    distro_id: Option<String>,
    listening_ports: Vec<String>,
}

impl ProbeReport {
    fn to_json(&self) -> Value {
        json!({
            "uname": self.uname,
            "distro_id": self.distro_id,
            "listening_ports": self.listening_ports,
        })
    }
}

/// Run `uname -sm` (required) plus the best-effort probes against `vps_id`.
/// Any transport/auth/host-key failure is an error — host-key mismatch
/// surfaces its own [`remotease_ssh::SshError::HostKeyChanged`] message.
async fn probe_box(pool: &SshPool, vps_id: i64) -> Result<ProbeReport, CapabilityError> {
    let uname = pool
        .exec(vps_id, "uname -sm")
        .await
        .map_err(|e| internal(format!("probe exec failed: {e}")))?;
    if uname.exit != 0 {
        return Err(internal(format!(
            "probe failed (exit {}): {}",
            uname.exit,
            uname.stderr.trim()
        )));
    }
    let distro_id = best_effort(pool, vps_id, "cat /etc/os-release")
        .await
        .and_then(|s| parse_os_release_id(&s));
    let listening_ports = best_effort(pool, vps_id, "ss -tln")
        .await
        .map(|s| parse_listen_ports(&s))
        .unwrap_or_default();
    Ok(ProbeReport {
        uname: uname.stdout.trim().to_string(),
        distro_id,
        listening_ports,
    })
}

/// Run a probe command; `None` on any failure — these fields are optional
/// enrichment, never the reachability signal.
async fn best_effort(pool: &SshPool, vps_id: i64, cmd: &str) -> Option<String> {
    let out = pool.exec(vps_id, cmd).await.ok()?;
    (out.exit == 0).then_some(out.stdout)
}

/// `ID=` line of `/etc/os-release` (e.g. `ubuntu`, `debian`).
fn parse_os_release_id(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        l.strip_prefix("ID=")
            .map(|v| v.trim_matches('"').to_string())
    })
}

/// Local `address:port` column of `ss -tln` output, one per LISTEN line.
fn parse_listen_ports(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut cols = l.split_whitespace();
            if cols.next()? == "LISTEN" {
                cols.nth(2).map(str::to_string)
            } else {
                None
            }
        })
        .collect()
}

/// JSON view of an inventory row — refs only; `Vps` never carries material.
pub(crate) fn vps_json(v: &Vps) -> Value {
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
        "status": v.status,
    })
}

/// `vps.import{ip, ssh_port?, root_password, name?}` — store the root
/// password under an opaque ref, create the inventory row, then probe over
/// password auth. A box that cannot be reached keeps its row (flagged
/// `unreachable`) and fails the call naming the row id.
pub struct ImportCapability;

#[async_trait]
impl Capability for ImportCapability {
    fn name(&self) -> &'static str {
        "vps.import"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "ip": { "type": "string" },
                    "ssh_port": { "type": "integer", "default": 22 },
                    "root_password": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["ip", "root_password"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "vps": { "type": "object" },
                    "probe": { "type": "object" }
                },
                "required": ["vps"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: false,
            human_only: false,
            long_running: false,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let ip: IpAddr = input["ip"]
            .as_str()
            .ok_or_else(|| CapabilityError::InvalidInput("ip must be a string".to_string()))?
            .parse()
            .map_err(|_| CapabilityError::InvalidInput("ip is not a valid address".to_string()))?;
        let ssh_port = match input.get("ssh_port") {
            None | Some(Value::Null) => 22,
            Some(v) => v
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(|| {
                    CapabilityError::InvalidInput("ssh_port out of range".to_string())
                })?,
        };
        let root_password = SecretString::from(
            input["root_password"]
                .as_str()
                .ok_or_else(|| {
                    CapabilityError::InvalidInput("root_password must be a string".to_string())
                })?
                .to_string(),
        );
        let name = input["name"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("vps-{ip}"));

        // The password leaves the call input only for the secrets store —
        // sealed immediately under an opaque ref.
        let secrets = Arc::clone(&ctx.secrets);
        let password_ref = tokio::task::spawn_blocking(move || {
            secrets.put(
                SecretKind::Password,
                root_password.expose_secret().as_bytes(),
            )
        })
        .await
        .map_err(|e| internal(format!("secrets put panicked: {e}")))?
        .map_err(|e| internal(format!("could not store password: {e}")))?;

        let vps = ctx
            .inventory
            .add_vps(NewVps {
                name,
                provider: None,
                ip,
                ssh_port,
                ssh_user: "root".to_string(),
                key_ref: None,
                password_ref: Some(password_ref),
            })
            .await
            .map_err(|e| internal(e.to_string()))?;

        // Probe over password auth; the first connect pins the host key.
        let pool = SshPool::new(Arc::clone(&ctx.secrets), ctx.inventory.clone());
        match probe_box(&pool, vps.id).await {
            Ok(report) => {
                ctx.inventory
                    .set_status(vps.id, VpsStatus::Reachable)
                    .await
                    .map_err(|e| inventory_err(e, vps.id))?;
                let row = ctx
                    .inventory
                    .get_vps(vps.id)
                    .await
                    .map_err(|e| inventory_err(e, vps.id))?;
                Ok(json!({
                    "vps": vps_json(&row),
                    "probe": report.to_json(),
                }))
            }
            Err(e) => {
                let _ = ctx
                    .inventory
                    .set_status(vps.id, VpsStatus::Unreachable)
                    .await;
                Err(internal(format!(
                    "vps {} recorded but unreachable: {e}",
                    vps.id
                )))
            }
        }
    }
}

/// `vps.probe{vps_id}` — re-run the reachability probe on a managed box and
/// refresh its status (`reachable`/`unreachable`) and host-key pin. A
/// changed host key fails hard via [`SshPool`]'s pinning, surfacing the
/// fingerprints to the caller.
pub struct ProbeCapability;

#[async_trait]
impl Capability for ProbeCapability {
    fn name(&self) -> &'static str {
        "vps.probe"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" }
                },
                "required": ["vps_id"],
                "additionalProperties": false
            }),
            output: json!({
                "type": "object",
                "properties": {
                    "vps_id": { "type": "integer" },
                    "status": { "type": "string" },
                    "host_key_fp": { "type": ["string", "null"] }
                },
                "required": ["vps_id", "status"]
            }),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: false,
            human_only: false,
            long_running: false,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = input["vps_id"].as_i64().ok_or_else(|| {
            CapabilityError::InvalidInput("vps_id must be an integer".to_string())
        })?;
        ctx.inventory
            .get_vps(vps_id)
            .await
            .map_err(|e| inventory_err(e, vps_id))?;

        let pool = SshPool::new(Arc::clone(&ctx.secrets), ctx.inventory.clone());
        match probe_box(&pool, vps_id).await {
            Ok(report) => {
                ctx.inventory
                    .set_status(vps_id, VpsStatus::Reachable)
                    .await
                    .map_err(|e| inventory_err(e, vps_id))?;
                let row = ctx
                    .inventory
                    .get_vps(vps_id)
                    .await
                    .map_err(|e| inventory_err(e, vps_id))?;
                Ok(json!({
                    "vps_id": vps_id,
                    "status": "reachable",
                    "host_key_fp": row.host_key_fp,
                    "uname": report.uname,
                    "distro_id": report.distro_id,
                    "listening_ports": report.listening_ports,
                }))
            }
            Err(e) => {
                let _ = ctx
                    .inventory
                    .set_status(vps_id, VpsStatus::Unreachable)
                    .await;
                Err(internal(format!("vps {vps_id} unreachable: {e}")))
            }
        }
    }
}

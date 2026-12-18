//! `market.provision` — order a VPS through the linked provider and bring
//! it under management, as a durable approval-gated job.
//!
//! The `create` checkpoint is the money gate: everything before it is a
//! read (`provider.plans`), everything after it spends (`secrets.new_key`,
//! `provider.create`, `provider.wait`) or records the result
//! (`inventory.vps.add`, best-effort `ssh.probe`, `set_status`). The box is
//! key-only from birth — there is no password path.
//!
//! Every platform touch goes through the registry's primitives — the same
//! hop a wasm plugin's `cap_call` takes, so native and guest produce
//! identical audit and behavior.

use std::sync::Arc;

use async_trait::async_trait;
use remotease_registry::{
    CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler, JobMeta,
    JobRun, input_hash,
};
use serde_json::{Value, json};

use crate::core::{self, CoreError, ProvisionInput};

fn internal(msg: impl Into<String>) -> CapabilityError {
    CapabilityError::Internal(msg.into())
}

/// Map the shared core's errors onto this shell's error type — variants
/// line up one-to-one so the wire code matches the guest's.
fn cerr(e: CoreError) -> CapabilityError {
    match e {
        CoreError::InvalidInput(m) => CapabilityError::InvalidInput(m),
        CoreError::NotFound(m) => CapabilityError::NotFound(m),
        CoreError::Internal(m) => CapabilityError::Internal(m),
    }
}

/// The registry hop every platform access takes — same actor, same
/// audit, same flag checks as a direct caller or a plugin `cap_call`.
async fn cap(ctx: &CallCtx, name: &str, input: Value) -> Result<Value, CapabilityError> {
    ctx.registry.invoke_nested(ctx, name, input).await
}

/// `market.provision{provider, plan_id, region, name}` → `{job_id}` —
/// submits the durable provision job. Destructive + long-running: the
/// job orders real infrastructure behind its `create` approval gate.
pub struct ProvisionCapability;

#[async_trait]
impl Capability for ProvisionCapability {
    fn name(&self) -> &str {
        "market.provision"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::provision();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: true,
            human_only: false,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let parsed = core::provision_input(&input).map_err(cerr)?;

        // Fail fast on an unknown provider or plan id rather than
        // submitting a job doomed to fail at the same lookup.
        let plans = cap(
            ctx,
            "provider.plans",
            json!({ "provider": parsed.provider }),
        )
        .await?;
        core::find_plan(&plans, &parsed.plan_id).map_err(cerr)?;

        let job_id = ctx
            .jobs
            .submit(
                Arc::new(ProvisionJob { input: parsed }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    requires_approval: true,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The durable job `market.provision` submits. `create` is the approval
/// gate: the catalog read and the approval line happen before it, the
/// spend happens after.
struct ProvisionJob {
    input: ProvisionInput,
}

#[async_trait]
impl JobHandler for ProvisionJob {
    fn summary(&self) -> Option<String> {
        Some(format!(
            "Order new server {} ({}, {}) from {}",
            self.input.name, self.input.plan_id, self.input.region, self.input.provider
        ))
    }

    fn destructive_steps(&self) -> Vec<String> {
        vec![core::CREATE_STEP.to_string()]
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        // Re-read the catalog inside the job: the price on the approval
        // line is current at execution time, not at submission.
        let plans = cap(
            ctx,
            "provider.plans",
            json!({ "provider": self.input.provider }),
        )
        .await?;
        let plan = core::find_plan(&plans, &self.input.plan_id).map_err(cerr)?;
        // The approval line quotes the chosen region's own price when the
        // provider prices by location (Hetzner) — the catalog's min-across-
        // locations price would mislead the approver elsewhere.
        let monthly_usd = plan
            .price_by_region
            .get(&self.input.region)
            .copied()
            .unwrap_or(plan.price_monthly_usd);
        job.log(&format!(
            "provision {} plan {} ({}) in {} — ${}/mo",
            self.input.provider, self.input.plan_id, plan.name, self.input.region, monthly_usd
        ))
        .await?;

        // The approval gate — `provider.create` may only run past this
        // line, after a human has seen the order above.
        job.checkpoint(core::CREATE_STEP).await?;

        // The box is key-only from birth: the private half is sealed as
        // an opaque ref inside `secrets.new_key` and never leaves it.
        let new_key = cap(ctx, "secrets.new_key", json!({ "label": "remotease" })).await?;
        let key_ref = new_key["ref"]
            .as_str()
            .ok_or_else(|| internal("secrets.new_key reply missing ref"))?
            .to_string();
        let pubkey = new_key["public_key"]
            .as_str()
            .ok_or_else(|| internal("secrets.new_key reply missing public_key"))?
            .to_string();
        job.log(&format!("generated deploy key {key_ref}")).await?;

        let created = cap(
            ctx,
            "provider.create",
            json!({
                "provider": self.input.provider,
                "plan_id": self.input.plan_id,
                "region": self.input.region,
                "name": self.input.name,
                "ssh_pubkey": pubkey,
            }),
        )
        .await?;
        let server_id = created["server_id"]
            .as_str()
            .ok_or_else(|| internal("provider.create reply missing server_id"))?
            .to_string();
        // Best-effort: the server now exists, so a cancellation landing
        // here must not abort before it is registered. The cancel is
        // honoured at the next checkpoint inside `finish`.
        let _ = job
            .log(&format!(
                "ordered {} server {server_id}",
                self.input.provider
            ))
            .await;

        // Past this point a server exists at the provider no matter how
        // the job ends. A failure logs the server_id so a human can run
        // `provider.delete` — the job never auto-deletes: cleanup is a
        // deliberate, user-initiated act.
        match self
            .finish(ctx, job, &server_id, &key_ref, monthly_usd)
            .await
        {
            Ok(out) => Ok(out),
            Err(e) => {
                let _ = job
                    .log(&format!(
                        "server {server_id} left running at {} — delete it via provider.delete",
                        self.input.provider
                    ))
                    .await;
                Err(e)
            }
        }
    }
}

impl ProvisionJob {
    /// Everything after the order: wait for the ip, write the inventory
    /// row, best-effort probe, commit the status.
    async fn finish(
        &self,
        ctx: &CallCtx,
        job: &dyn JobRun,
        server_id: &str,
        key_ref: &str,
        monthly_usd: f64,
    ) -> Result<Value, CapabilityError> {
        let waited = cap(
            ctx,
            "provider.wait",
            json!({ "provider": self.input.provider, "server_id": server_id }),
        )
        .await?;
        let ip = waited["ip"]
            .as_str()
            .ok_or_else(|| internal("provider.wait reply missing ip"))?
            .to_string();
        // Best-effort: registration below must happen even if a cancel landed.
        let _ = job.log(&format!("{server_id} is active at {ip}")).await;

        let row = cap(
            ctx,
            "inventory.vps.add",
            json!({
                "name": self.input.name,
                "provider": self.input.provider,
                "ip": ip,
                "ssh_port": 22,
                "ssh_user": "root",
                "key_ref": key_ref,
                "external_id": server_id,
            }),
        )
        .await?;
        let vps_id = row["id"]
            .as_i64()
            .ok_or_else(|| internal("inventory.vps.add reply missing id"))?;

        // Best-effort probe: a fresh box may not have sshd up yet. An
        // unreachable box keeps its row — the server was already paid
        // for — and the job still completes, flagged `unreachable`.
        let reachable = match cap(ctx, "ssh.probe", json!({ "vps_id": vps_id })).await {
            Ok(out) => out["reachable"].as_bool() == Some(true),
            Err(e) => {
                let _ = job.log(&format!("probe failed: {e}")).await;
                false
            }
        };
        let status = if reachable {
            "reachable"
        } else {
            "unreachable"
        };
        let row = cap(
            ctx,
            "inventory.vps.set_status",
            json!({ "id": vps_id, "status": status }),
        )
        .await?;
        let _ = job.log(&format!("vps {vps_id} recorded ({status})")).await;

        Ok(json!({
            "vps": row,
            "ip": ip,
            "monthly_usd": monthly_usd,
        }))
    }
}

/// `market.destroy{provider, server_id}` → `{job_id}` — submits the
/// durable destroy job. Destructive + approval-gated: the job calls
/// `provider.delete` only past its `destroy` checkpoint, so a human sees
/// what is about to be torn down before it happens.
pub struct DestroyCapability;

#[async_trait]
impl Capability for DestroyCapability {
    fn name(&self) -> &str {
        "market.destroy"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::destroy();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags {
            destructive: true,
            human_only: false,
            long_running: true,
        }
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let provider = input["provider"].as_str().ok_or_else(|| {
            CapabilityError::InvalidInput("provider must be a string".to_string())
        })?;
        let server_id = input["server_id"].as_str().ok_or_else(|| {
            CapabilityError::InvalidInput("server_id must be a string".to_string())
        })?;
        let box_name = match cap(ctx, "inventory.vps.list", json!({})).await {
            Ok(rows) => rows.as_array().and_then(|rows| {
                rows.iter()
                    .find(|r| {
                        r["provider"].as_str() == Some(provider)
                            && r["external_id"].as_str() == Some(server_id)
                    })
                    .and_then(|r| r["name"].as_str().map(str::to_string))
            }),
            Err(_) => None,
        };
        let job_id = ctx
            .jobs
            .submit(
                Arc::new(DestroyJob {
                    provider: provider.to_string(),
                    server_id: server_id.to_string(),
                    box_name,
                }),
                JobMeta {
                    capability: self.name().to_string(),
                    input_hash: input_hash(&input),
                    actor: ctx.actor.clone(),
                    requires_approval: true,
                },
            )
            .await?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The durable job `market.destroy` submits — `destroy` is the approval
/// gate before the provider-side teardown.
struct DestroyJob {
    provider: String,
    server_id: String,
    /// The inventory box this server backs, when one is recorded.
    box_name: Option<String>,
}

#[async_trait]
impl JobHandler for DestroyJob {
    fn summary(&self) -> Option<String> {
        let who = match &self.box_name {
            Some(n) => format!("{n} (server {} at {})", self.server_id, self.provider),
            None => format!("server {} at {}", self.server_id, self.provider),
        };
        Some(format!("Destroy {who}"))
    }

    fn destructive_steps(&self) -> Vec<String> {
        vec![core::DESTROY_STEP.to_string()]
    }

    async fn run(&self, ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.log(&format!(
            "destroy {} server {}",
            self.provider, self.server_id
        ))
        .await?;
        job.checkpoint(core::DESTROY_STEP).await?;
        cap(
            ctx,
            "provider.delete",
            json!({ "provider": self.provider, "server_id": self.server_id }),
        )
        .await?;
        // The provider-side box is gone — any managed inventory row for
        // it (the `external_id` provision wrote) is marked `destroyed` so
        // the fleet list doesn't keep offering a dead box. Lookup gaps
        // only log: the teardown already succeeded.
        match cap(ctx, "inventory.vps.list", json!({})).await {
            Ok(rows) => {
                for row in rows.as_array().into_iter().flatten() {
                    let matches = row["provider"].as_str() == Some(self.provider.as_str())
                        && row["external_id"].as_str() == Some(self.server_id.as_str());
                    let Some(id) = row["id"].as_i64() else {
                        continue;
                    };
                    if !matches {
                        continue;
                    }
                    match cap(
                        ctx,
                        "inventory.vps.set_status",
                        json!({ "id": id, "status": "destroyed" }),
                    )
                    .await
                    {
                        Ok(_) => {
                            job.log(&format!("vps {id} marked destroyed")).await?;
                        }
                        Err(e) => {
                            job.log(&format!("vps {id} status update failed: {e}"))
                                .await?;
                        }
                    }
                }
            }
            Err(e) => {
                job.log(&format!("inventory lookup failed: {e}")).await?;
            }
        }
        job.log(&format!("server {} destroyed", self.server_id))
            .await?;
        Ok(json!({ "deleted": true }))
    }
}

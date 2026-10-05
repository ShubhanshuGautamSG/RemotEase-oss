//! `marketplace` as a wasm32-wasip1 plugin — the same capabilities the
//! in-tree registration provides (`market.search`, `market.provision`,
//! `market.destroy`), identical names, schemas, flags, and outputs.
//!
//! The guest has no filesystem, no network, and no ambient authority:
//! every platform touch is a `remotease.cap_call` into the platform
//! primitives (`provider.*`, `secrets.new_key`, `inventory.vps.*`,
//! `ssh.probe`), all declared in the manifest's `required_caps` and
//! carried under the caller's actor by the host. `market.provision`
//! submits itself as a durable job via `job_submit` and, when re-invoked
//! inside that job, runs the order with `job_checkpoint` gating `create`
//! behind approval — the money gate.
//!
//! Pure logic — input parsing, the filter/sort, plan-row decoding,
//! schemas — is shared verbatim with the native impls via
//! [`remotease_app_marketplace::core`], so the two shells cannot drift.
//!
//! Build: `cargo build -p remotease-app-marketplace --bin market_plugin
//! --target wasm32-wasip1`; install: `remotease plugins install
//! target/…/market_plugin.wasm`.

use remotease_app_marketplace::core::{self, CoreError, ProvisionInput};
use remotease_plugin_sdk::abi::{
    ABI_VERSION, FlagsDecl, PluginCapabilityDecl, PluginManifest, SchemaDecl,
};
use remotease_plugin_sdk::serde_json::{Value, json};
use remotease_plugin_sdk::{GuestError, PluginCapability, PluginCtx, plugin_main};

fn internal(msg: impl Into<String>) -> GuestError {
    GuestError::Internal(msg.into())
}

/// Map the shared core's errors onto this shell's error type — variants
/// line up one-to-one so the wire code matches the native side's.
fn gerr(e: CoreError) -> GuestError {
    match e {
        CoreError::InvalidInput(_) => GuestError::InvalidInput,
        CoreError::NotFound(_) => GuestError::NotFound,
        CoreError::Internal(m) => GuestError::Internal(m),
    }
}

/// The guest's only outward door. Both call sites and reviewers should
/// see the allowlist truth plainly: anything not in `required_caps` is
/// refused host-side.
fn cap(ctx: &PluginCtx, name: &str, input: Value) -> Result<Value, GuestError> {
    ctx.cap_call(name, input)
}

/// `(input, output)` schema → a decl with `flags` and no gated steps —
/// the common shape for every non-job capability.
fn decl_of(name: &str, schemas: (Value, Value), flags: FlagsDecl) -> PluginCapabilityDecl {
    PluginCapabilityDecl {
        name: name.to_string(),
        flags,
        schema: SchemaDecl {
            input: schemas.0,
            output: schemas.1,
        },
        gated_steps: None,
    }
}

const NO_FLAGS: FlagsDecl = FlagsDecl {
    destructive: false,
    human_only: false,
    long_running: false,
};

/// `market.search` — `provider.plans` + [`core::search_filter`]. The
/// `market_plans` cache stays reachable through that one primitive only,
/// so curated-seed and live-merge rules apply identically here.
#[derive(Default)]
struct Search;

impl PluginCapability for Search {
    fn decl() -> PluginCapabilityDecl {
        decl_of("market.search", core::schema::search(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let filter = core::search_input(&input).map_err(gerr)?;

        // Scope the catalog read to the provider filter when given —
        // `provider.plans` rejects unknown ids with NotFound.
        let req = match &filter.provider {
            Some(p) => json!({ "provider": p }),
            None => json!({}),
        };
        let out = cap(ctx, "provider.plans", req)?;
        let rows = out["plans"]
            .as_array()
            .ok_or_else(|| internal("provider.plans reply missing plans"))?;
        let mut plans = Vec::with_capacity(rows.len());
        for row in rows {
            plans.push(core::MarketPlan::from_json(row).map_err(gerr)?);
        }

        let filtered = core::search_filter(plans, &filter);
        Ok(json!({
            "plans": filtered.iter().map(core::MarketPlan::to_json).collect::<Vec<_>>()
        }))
    }
}

/// `market.provision` — a non-job invoke submits itself as a durable job
/// (`job_submit`, approval always required); the runner then re-invokes
/// this capability with `in_job` set, and the order runs here with
/// `job_checkpoint` gating the `create` step.
#[derive(Default)]
struct Provision;

impl PluginCapability for Provision {
    fn decl() -> PluginCapabilityDecl {
        let mut decl = decl_of(
            "market.provision",
            core::schema::provision(),
            FlagsDecl {
                destructive: true,
                human_only: false,
                long_running: true,
            },
        );
        // The money gate — declared here so the host-side job handler
        // parks at `job_checkpoint` exactly like the native
        // `destructive_steps`.
        decl.gated_steps = Some(vec![core::CREATE_STEP.to_string()]);
        decl
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let parsed = core::provision_input(&input).map_err(gerr)?;
        if ctx.in_job() {
            return run_job(ctx, &parsed);
        }

        // Same fail-fast as native: an unknown provider or plan id errors
        // now rather than inside a doomed job.
        let plans = cap(
            ctx,
            "provider.plans",
            json!({ "provider": parsed.provider }),
        )?;
        core::find_plan(&plans, &parsed.plan_id).map_err(gerr)?;

        let job_id = ctx.job_submit("market.provision", input, true)?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The `in_job` path of `market.provision` — the guest twin of
/// `ProvisionJob::run`. `create` is the approval gate: the catalog read
/// and the approval line happen before it, the spend happens after.
fn run_job(ctx: &PluginCtx, input: &ProvisionInput) -> Result<Value, GuestError> {
    // Re-read the catalog inside the job: the price on the approval line
    // is current at execution time, not at submission.
    let plans = cap(ctx, "provider.plans", json!({ "provider": input.provider }))?;
    let plan = core::find_plan(&plans, &input.plan_id).map_err(gerr)?;
    // Region-specific price on the approval line when the provider
    // prices by location — same rule as the native twin.
    let monthly_usd = plan
        .price_by_region
        .get(&input.region)
        .copied()
        .unwrap_or(plan.price_monthly_usd);
    ctx.log(&format!(
        "provision {} plan {} ({}) in {} — ${}/mo",
        input.provider, input.plan_id, plan.name, input.region, monthly_usd
    ));

    // The approval gate — `provider.create` may only run past this line,
    // after a human has seen the order above.
    ctx.job_checkpoint(core::CREATE_STEP)?;

    // The box is key-only from birth: the private half is sealed as an
    // opaque ref inside `secrets.new_key` and never enters the guest.
    let new_key = cap(ctx, "secrets.new_key", json!({ "label": "remotease" }))?;
    let key_ref = new_key["ref"]
        .as_str()
        .ok_or_else(|| internal("secrets.new_key reply missing ref"))?
        .to_string();
    let pubkey = new_key["public_key"]
        .as_str()
        .ok_or_else(|| internal("secrets.new_key reply missing public_key"))?
        .to_string();
    ctx.log(&format!("generated deploy key {key_ref}"));

    let created = cap(
        ctx,
        "provider.create",
        json!({
            "provider": input.provider,
            "plan_id": input.plan_id,
            "region": input.region,
            "name": input.name,
            "ssh_pubkey": pubkey,
        }),
    )?;
    let server_id = created["server_id"]
        .as_str()
        .ok_or_else(|| internal("provider.create reply missing server_id"))?
        .to_string();
    ctx.log(&format!("ordered {} server {server_id}", input.provider));

    // Past this point a server exists at the provider no matter how the
    // job ends. A failure logs the server_id so a human can run
    // `provider.delete` — the job never auto-deletes: cleanup is a
    // deliberate, user-initiated act.
    match finish(ctx, input, &server_id, &key_ref, monthly_usd) {
        Ok(out) => Ok(out),
        Err(e) => {
            ctx.log(&format!(
                "server {server_id} left running at {} — delete it via provider.delete",
                input.provider
            ));
            Err(e)
        }
    }
}

/// Everything after the order: wait for the ip, write the inventory row,
/// best-effort probe, commit the status.
fn finish(
    ctx: &PluginCtx,
    input: &ProvisionInput,
    server_id: &str,
    key_ref: &str,
    monthly_usd: f64,
) -> Result<Value, GuestError> {
    let waited = cap(
        ctx,
        "provider.wait",
        json!({ "provider": input.provider, "server_id": server_id }),
    )?;
    let ip = waited["ip"]
        .as_str()
        .ok_or_else(|| internal("provider.wait reply missing ip"))?
        .to_string();
    ctx.log(&format!("{server_id} is active at {ip}"));

    let row = cap(
        ctx,
        "inventory.vps.add",
        json!({
            "name": input.name,
            "provider": input.provider,
            "ip": ip,
            "ssh_port": 22,
            "ssh_user": "root",
            "key_ref": key_ref,
            "external_id": server_id,
        }),
    )?;
    let vps_id = row["id"]
        .as_i64()
        .ok_or_else(|| internal("inventory.vps.add reply missing id"))?;

    // Best-effort probe: a fresh box may not have sshd up yet. An
    // unreachable box keeps its row — the server was already paid for —
    // and the job still completes, flagged `unreachable`.
    let reachable = match cap(ctx, "ssh.probe", json!({ "vps_id": vps_id })) {
        Ok(out) => out["reachable"].as_bool() == Some(true),
        Err(e) => {
            ctx.log(&format!("probe failed: {e}"));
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
    )?;
    ctx.log(&format!("vps {vps_id} recorded ({status})"));

    Ok(json!({
        "vps": row,
        "ip": ip,
        "monthly_usd": monthly_usd,
    }))
}

/// `market.destroy` — a non-job invoke submits itself as a durable
/// approval-gated job; re-invoked inside the job it calls
/// `provider.delete` only past the `destroy` checkpoint — the guest twin
/// of `DestroyCapability`/`DestroyJob`.
#[derive(Default)]
struct Destroy;

impl PluginCapability for Destroy {
    fn decl() -> PluginCapabilityDecl {
        let mut decl = decl_of(
            "market.destroy",
            core::schema::destroy(),
            FlagsDecl {
                destructive: true,
                human_only: false,
                long_running: true,
            },
        );
        decl.gated_steps = Some(vec![core::DESTROY_STEP.to_string()]);
        decl
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        if ctx.in_job() {
            ctx.log(&format!(
                "destroy {} server {}",
                input["provider"].as_str().unwrap_or("?"),
                input["server_id"].as_str().unwrap_or("?")
            ));
            ctx.job_checkpoint(core::DESTROY_STEP)?;
            cap(ctx, "provider.delete", input.clone())?;
            // Mark any managed inventory row for the destroyed server —
            // the box is gone, so the fleet list must not keep offering
            // it. Lookup gaps only log; the teardown already succeeded.
            if let Ok(rows) = cap(ctx, "inventory.vps.list", json!({})) {
                let provider = input["provider"].as_str().unwrap_or_default();
                let server_id = input["server_id"].as_str().unwrap_or_default();
                for row in rows.as_array().into_iter().flatten() {
                    let matches = row["provider"].as_str() == Some(provider)
                        && row["external_id"].as_str() == Some(server_id);
                    if !matches {
                        continue;
                    }
                    if let Some(id) = row["id"].as_i64() {
                        match cap(
                            ctx,
                            "inventory.vps.set_status",
                            json!({ "id": id, "status": "destroyed" }),
                        ) {
                            Ok(_) => ctx.log(&format!("vps {id} marked destroyed")),
                            Err(e) => ctx.log(&format!("vps {id} status update failed: {e}")),
                        }
                    }
                }
            }
            return Ok(json!({ "deleted": true }));
        }
        let job_id = ctx.job_submit("market.destroy", input, true)?;
        Ok(json!({ "job_id": job_id }))
    }
}

fn manifest() -> PluginManifest {
    PluginManifest {
        abi: ABI_VERSION,
        id: "marketplace".to_string(),
        name: "Remotease Marketplace".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: Vec::new(), // plugin_main! fills this from decls
        required_caps: [
            "provider.list",
            "provider.link",
            "provider.plans",
            "provider.sync",
            "provider.create",
            "provider.status",
            "provider.wait",
            "provider.delete",
            "secrets.new_key",
            "inventory.vps.add",
            "inventory.vps.list",
            "inventory.vps.set_status",
            "ssh.probe",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
    }
}

plugin_main!(manifest(), [Search, Provision, Destroy]);

fn main() {}

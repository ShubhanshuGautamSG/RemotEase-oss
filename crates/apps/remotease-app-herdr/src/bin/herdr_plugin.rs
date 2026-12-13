//! `herdr` as a wasm32-wasip1 plugin: sets up herdr-core (+ `hc`) on any
//! inventory box. Capabilities: `herdr.status`, `herdr.recorded`,
//! `herdr.install`, `herdr.upgrade`, `herdr.remove`.
//!
//! The guest has no filesystem, network, or ambient authority: every
//! platform touch is a `cap_call` (`ssh.*`, `inventory.vps.*`) declared in
//! `required_caps`. Observed per-box state lives in the plugin's own kv
//! namespace (`plugin:herdr`), so no inventory schema change is needed.
//! The installer is downloaded and run on the box via `ssh.exec`.
//!
//! Build: `cargo build -p remotease-app-herdr --bin herdr_plugin
//! --target wasm32-wasip1`; install: `remotease plugins install <wasm>`.

use remotease_app_dev::core::script_cmd;
use remotease_app_herdr::core::{self, CoreError};
use remotease_app_vps::core::clip;
use remotease_plugin_sdk::abi::{
    ABI_VERSION, FlagsDecl, PluginCapabilityDecl, PluginManifest, SchemaDecl,
};
use remotease_plugin_sdk::serde_json::{Value, json};
use remotease_plugin_sdk::{GuestError, PluginCapability, PluginCtx, plugin_main};

fn internal(msg: impl Into<String>) -> GuestError {
    GuestError::Internal(msg.into())
}

fn gerr(e: CoreError) -> GuestError {
    match e {
        CoreError::InvalidInput(_) => GuestError::InvalidInput,
    }
}

fn exec(
    ctx: &PluginCtx,
    vps_id: i64,
    user: Option<&str>,
    script: &str,
) -> Result<Value, GuestError> {
    let mut input = json!({ "vps_id": vps_id, "cmd": script_cmd(script) });
    if let Some(user) = user {
        input["user"] = json!(user);
    }
    ctx.cap_call("ssh.exec", input)
}

/// Run a script and require exit 0, returning stdout.
fn exec_ok(
    ctx: &PluginCtx,
    vps_id: i64,
    user: Option<&str>,
    script: &str,
    what: &str,
) -> Result<String, GuestError> {
    let out = exec(ctx, vps_id, user, script)?;
    if out["exit_code"].as_i64() != Some(0) {
        return Err(internal(format!(
            "{what} failed (exit {}): {}",
            out["exit_code"],
            clip(out["stderr"].as_str().unwrap_or_default())
        )));
    }
    Ok(out["stdout"].as_str().unwrap_or_default().to_string())
}

fn require_reachable(ctx: &PluginCtx, vps_id: i64) -> Result<(), GuestError> {
    match ctx.cap_call("ssh.probe", json!({ "vps_id": vps_id })) {
        Ok(out) if out["reachable"].as_bool() == Some(true) => Ok(()),
        Ok(_) | Err(GuestError::NotFound) => Err(GuestError::InvalidInput),
        Err(e) => Err(e),
    }
}

fn now_secs() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

/// Probe the box and remember what was observed.
fn probe_and_store(ctx: &PluginCtx, vps_id: i64, user: Option<&str>) -> Result<Value, GuestError> {
    let stdout = exec_ok(ctx, vps_id, user, &core::probe_script(), "probe")?;
    let status = core::parse_probe(&stdout);
    let rec = core::record(vps_id, &status, &now_secs());
    ctx.kv_set(&core::kv_key(vps_id), rec.clone())?;
    Ok(rec)
}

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
const LONG_RUNNING: FlagsDecl = FlagsDecl {
    destructive: false,
    human_only: false,
    long_running: true,
};

#[derive(Default)]
struct Status;

impl PluginCapability for Status {
    fn decl() -> PluginCapabilityDecl {
        decl_of("herdr.status", core::schema::status(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let vps_id = core::vps_id(&input).map_err(gerr)?;
        let user = core::user(&input).map_err(gerr)?;
        ctx.cap_call("inventory.vps.get", json!({ "id": vps_id }))?;
        require_reachable(ctx, vps_id)?;
        probe_and_store(ctx, vps_id, user.as_deref())
    }
}

#[derive(Default)]
struct Recorded;

impl PluginCapability for Recorded {
    fn decl() -> PluginCapabilityDecl {
        decl_of("herdr.recorded", core::schema::recorded(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let ids: Vec<i64> = match input.get("vps_id") {
            None | Some(Value::Null) => ctx
                .cap_call("inventory.vps.list", json!({}))?
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v["id"].as_i64())
                .collect(),
            Some(_) => vec![core::vps_id(&input).map_err(gerr)?],
        };
        let mut boxes = Vec::new();
        for id in ids {
            if let Some(rec) = ctx.kv_get(&core::kv_key(id))? {
                boxes.push(rec);
            }
        }
        Ok(json!({ "boxes": boxes }))
    }
}

#[derive(Default)]
struct Install;
#[derive(Default)]
struct Upgrade;

fn submit(ctx: &PluginCtx, name: &'static str, input: Value) -> Result<Value, GuestError> {
    let parsed = core::op_input(&input).map_err(gerr)?;
    ctx.cap_call("inventory.vps.get", json!({ "id": parsed.vps_id }))?;
    let job_id = ctx.job_submit(name, input, false)?;
    Ok(json!({ "job_id": job_id }))
}

fn run_install_job(
    ctx: &PluginCtx,
    input: &core::OpInput,
    verb: &str,
) -> Result<Value, GuestError> {
    let vps_id = input.vps_id;
    ctx.cap_call("inventory.vps.get", json!({ "id": vps_id }))?;
    ctx.log(&format!("herdr.{verb} on vps {vps_id}"));
    require_reachable(ctx, vps_id)?;

    let script = core::install_script(verb, input.version.as_deref());
    let report = exec_ok(
        ctx,
        vps_id,
        input.user.as_deref(),
        &script,
        &format!("{verb} script"),
    )?;
    if !report.trim().is_empty() {
        ctx.log(&clip(report.trim()));
    }

    // A clean exit is not proof — re-probe and refuse to record a lie.
    let rec = probe_and_store(ctx, vps_id, input.user.as_deref())?;
    if rec["installed"].as_bool() != Some(true) {
        return Err(internal(format!(
            "verify failed: herdr-core not found after {verb}"
        )));
    }
    ctx.log(&format!(
        "{verb} complete — {}",
        rec["version"].as_str().unwrap_or("unversioned")
    ));
    Ok(rec)
}

impl PluginCapability for Install {
    fn decl() -> PluginCapabilityDecl {
        decl_of("herdr.install", core::schema::install(), LONG_RUNNING)
    }
    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        if ctx.in_job() {
            let parsed = core::op_input(&input).map_err(gerr)?;
            return run_install_job(ctx, &parsed, "install");
        }
        submit(ctx, "herdr.install", input)
    }
}

impl PluginCapability for Upgrade {
    fn decl() -> PluginCapabilityDecl {
        decl_of("herdr.upgrade", core::schema::upgrade(), LONG_RUNNING)
    }
    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        if ctx.in_job() {
            let parsed = core::op_input(&input).map_err(gerr)?;
            return run_install_job(ctx, &parsed, "upgrade");
        }
        submit(ctx, "herdr.upgrade", input)
    }
}

#[derive(Default)]
struct Remove;

impl PluginCapability for Remove {
    fn decl() -> PluginCapabilityDecl {
        let mut decl = decl_of(
            "herdr.remove",
            core::schema::remove(),
            FlagsDecl {
                destructive: true,
                human_only: false,
                long_running: true,
            },
        );
        decl.gated_steps = Some(vec![core::REMOVE_STEP.to_string()]);
        decl
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let parsed = core::op_input(&input).map_err(gerr)?;
        if !ctx.in_job() {
            ctx.cap_call("inventory.vps.get", json!({ "id": parsed.vps_id }))?;
            let job_id = ctx.job_submit("herdr.remove", input, true)?;
            return Ok(json!({ "job_id": job_id }));
        }
        let vps_id = parsed.vps_id;
        ctx.log(&format!(
            "herdr.remove on vps {vps_id} — herdr-core and its hc link will be deleted"
        ));
        // No remote `rm` may run before this line.
        ctx.job_checkpoint(core::REMOVE_STEP)?;
        let report = exec_ok(
            ctx,
            vps_id,
            parsed.user.as_deref(),
            &core::remove_script(),
            "remove script",
        )?;
        if !report.trim().is_empty() {
            ctx.log(&clip(report.trim()));
        }
        // Record observed reality, not the intent.
        probe_and_store(ctx, vps_id, parsed.user.as_deref())
    }
}

fn manifest() -> PluginManifest {
    PluginManifest {
        abi: ABI_VERSION,
        id: "herdr".to_string(),
        name: "Herdr (multi-agent sessions)".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: Vec::new(),
        required_caps: [
            "ssh.exec",
            "ssh.probe",
            "inventory.vps.get",
            "inventory.vps.list",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
    }
}

plugin_main!(manifest(), [Status, Recorded, Install, Upgrade, Remove]);

fn main() {}

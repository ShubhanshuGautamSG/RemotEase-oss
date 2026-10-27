//! `clis` as a wasm32-wasip1 plugin — the same four capabilities the
//! in-tree registration provides (`clis.list`, `clis.install`,
//! `clis.upgrade`, `clis.remove`), identical names, schemas, flags,
//! and outputs.
//!
//! The guest has no filesystem, no network, and no ambient authority:
//! every platform touch is a `remotease.cap_call` into the platform
//! primitives (`ssh.*`, `inventory.vps.*`, `inventory.clis.*`), all
//! declared in the manifest's `required_caps` and carried under the
//! caller's actor by the host. `clis.install`/`clis.upgrade`/
//! `clis.remove` submit themselves as durable jobs via `job_submit`
//! and, when re-invoked inside those jobs, run the fleet op with
//! `cap_call` — `clis.remove` parks at `job_checkpoint` `remove`
//! before any remote `rm`, exactly like the native `RemoveJob`'s
//! `destructive_steps`. The toolchain bootstrap and every package
//! download run on the VPS via `ssh.exec`; the guest (and host) never
//! fetch them.
//!
//! Pure logic — the catalog, generated script text, probe parsing,
//! input validation, state records, schemas — is shared verbatim with
//! the native impls via [`remotease_app_clis::core`], so the two
//! shells cannot drift.
//!
//! Build: `cargo build -p remotease-app-clis --bin clis_plugin
//! --target wasm32-wasip1`; install: `remotease plugins install
//! target/…/clis_plugin.wasm`.

use remotease_app_clis::core::{self, CoreError};
use remotease_app_dev::core::script_cmd;
use remotease_app_vps::core::clip;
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

/// `ssh.exec` on `vps_id` — the only way the guest reaches a box.
/// `user: None` means the box's orchestration identity, unchanged.
fn exec(ctx: &PluginCtx, vps_id: i64, user: Option<&str>, cmd: &str) -> Result<Value, GuestError> {
    let mut input = json!({ "vps_id": vps_id, "cmd": cmd });
    if let Some(user) = user {
        input["user"] = json!(user);
    }
    cap(ctx, "ssh.exec", input)
}

/// The box must answer before anything runs on it — the reachability
/// gate `clis.list` and the fleet jobs share. A transport error (e.g.
/// a host-key change) propagates; a clean "unreachable" verdict — or
/// the row having vanished — is an input problem.
fn require_reachable(ctx: &PluginCtx, vps_id: i64) -> Result<(), GuestError> {
    match cap(ctx, "ssh.probe", json!({ "vps_id": vps_id })) {
        Ok(out) if out["reachable"].as_bool() == Some(true) => Ok(()),
        // "box unreachable — provision/import first"
        Ok(_) | Err(GuestError::NotFound) => Err(GuestError::InvalidInput),
        Err(e) => Err(e),
    }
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

const LONG_RUNNING: FlagsDecl = FlagsDecl {
    destructive: false,
    human_only: false,
    long_running: true,
};

/// `clis.list` — probe every catalog tool on the box (one `ssh.exec`
/// running the generated composite probe) and persist the observed
/// state row into `app_kv` scope `clis` via `inventory.clis.set`.
/// The guest twin of `ListCapability`.
#[derive(Default)]
struct List;

impl PluginCapability for List {
    fn decl() -> PluginCapabilityDecl {
        decl_of("clis.list", core::schema::list(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let vps_id = core::vps_id(&input).map_err(gerr)?;

        // Fail fast on an unknown box — and before any remote exec.
        cap(ctx, "inventory.vps.get", json!({ "id": vps_id }))?;
        require_reachable(ctx, vps_id)?;

        // One exec: the composite probe script, base64'd onto bash.
        let script = core::probe_script();
        let out = exec(ctx, vps_id, None, &script_cmd(&script))?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "probe failed (exit {}): {}",
                out["exit_code"],
                clip(out["stderr"].as_str().unwrap_or_default())
            )));
        }

        let statuses = core::probe_statuses(out["stdout"].as_str().unwrap_or_default());

        // Persist the observed row before replying — a caller that
        // sees the reply can trust `inventory.clis.get` to agree.
        cap(
            ctx,
            "inventory.clis.set",
            json!({ "record": core::record(vps_id, &statuses) }),
        )?;

        Ok(json!({
            "tools": statuses.iter().map(|s| json!({
                "name": s.name,
                "installed": s.installed,
                "version": s.version,
            })).collect::<Vec<_>>(),
        }))
    }
}

/// `clis.install` — a non-job invoke submits itself as a durable job
/// (`job_submit`, *not* approval-gated: it installs software the
/// caller asked for and destroys nothing); the runner then re-invokes
/// this capability with `in_job` set and the install runs here — the
/// guest twin of `InstallCapability`/`ToolJob`.
#[derive(Default)]
struct Install;

/// `clis.upgrade` — same job shape as install; the generated script
/// targets the latest release. The guest twin of `UpgradeCapability`.
#[derive(Default)]
struct Upgrade;

/// The non-job path `clis.install`/`clis.upgrade` share: validate the
/// input, fail fast on an unknown box rather than submitting a doomed
/// job, then `job_submit` under the capability's own name.
fn submit(ctx: &PluginCtx, self_name: &'static str, input: Value) -> Result<Value, GuestError> {
    let parsed = core::op_input(&input).map_err(gerr)?;
    cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id }))?;
    let job_id = ctx.job_submit(self_name, input, false)?;
    Ok(json!({ "job_id": job_id }))
}

impl PluginCapability for Install {
    fn decl() -> PluginCapabilityDecl {
        decl_of("clis.install", core::schema::install(), LONG_RUNNING)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        if ctx.in_job() {
            let parsed = core::op_input(&input).map_err(gerr)?;
            return run_tool_job(ctx, &parsed, "install");
        }
        submit(ctx, "clis.install", input)
    }
}

impl PluginCapability for Upgrade {
    fn decl() -> PluginCapabilityDecl {
        decl_of("clis.upgrade", core::schema::upgrade(), LONG_RUNNING)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        if ctx.in_job() {
            let parsed = core::op_input(&input).map_err(gerr)?;
            return run_tool_job(ctx, &parsed, "upgrade");
        }
        submit(ctx, "clis.upgrade", input)
    }
}

/// The `in_job` path of `clis.install`/`clis.upgrade` — the guest twin
/// of `ToolJob::run`: re-check the row → reachability gate → the
/// generated script → single-tool re-probe → merge the persisted row.
fn run_tool_job(
    ctx: &PluginCtx,
    input: &core::OpInput,
    verb: &'static str,
) -> Result<Value, GuestError> {
    let vps_id = input.vps_id;
    let tool = input.tool;

    // The row must still exist — the box may have been removed
    // between submission and run.
    cap(ctx, "inventory.vps.get", json!({ "id": vps_id }))?;
    ctx.log(&format!("clis.{verb} {} on vps {vps_id}", tool.name));

    require_reachable(ctx, vps_id)?;

    // The generated script crosses as base64 on bash's stdin — the
    // toolchain bootstrap and package download run on the box, in
    // one exec.
    let script = match verb {
        "upgrade" => core::upgrade_script(tool),
        _ => core::install_script(tool),
    };
    let out = exec(ctx, vps_id, input.user.as_deref(), &script_cmd(&script))?;
    if out["exit_code"].as_i64() != Some(0) {
        return Err(internal(format!(
            "{verb} script failed (exit {}): {}",
            out["exit_code"],
            clip(out["stderr"].as_str().unwrap_or_default())
        )));
    }

    // Verify: the script's own exit-0 is not proof — re-probe the
    // one tool. A clean exit without the binary on PATH means the
    // box lied; no row may claim the install.
    let probe = exec(
        ctx,
        vps_id,
        input.user.as_deref(),
        &script_cmd(&core::probe_one(tool)),
    )?;
    if probe["exit_code"].as_i64() != Some(0) {
        return Err(internal(format!(
            "re-probe failed (exit {}): {}",
            probe["exit_code"],
            clip(probe["stderr"].as_str().unwrap_or_default())
        )));
    }
    let version = match core::probe_one_result(probe["stdout"].as_str().unwrap_or_default()) {
        Some(version) => version,
        None => {
            return Err(internal(format!(
                "verify failed: {} is not on PATH after {verb}",
                tool.binary
            )));
        }
    };

    // Fold this tool's observed state into the stored row via
    // `merge_tool` — a server-side read-modify-write, so a sibling job
    // that landed while this one ran is never clobbered by a stale
    // whole-record write.
    cap(
        ctx,
        "inventory.clis.merge_tool",
        json!({
            "vps_id": vps_id,
            "tool": tool.name,
            "installed": true,
            "version": version.clone(),
        }),
    )?;

    ctx.log(&format!("{verb} complete — {}", tool.name));
    Ok(json!({
        "vps_id": vps_id,
        "tool": tool.name,
        "installed": true,
        "version": version,
    }))
}

/// `clis.remove` — a non-job invoke submits itself as a durable,
/// approval-gated job; re-invoked inside the job it runs the teardown
/// only past the `remove` `job_checkpoint`. The guest twin of
/// `RemoveCapability`/`RemoveJob` — `dev.uninstall`'s shape.
#[derive(Default)]
struct Remove;

impl PluginCapability for Remove {
    fn decl() -> PluginCapabilityDecl {
        let mut decl = decl_of(
            "clis.remove",
            core::schema::remove(),
            FlagsDecl {
                destructive: true,
                human_only: false,
                long_running: true,
            },
        );
        // The approval gate — declared here so the host-side job
        // handler parks at `job_checkpoint` exactly like the native
        // `destructive_steps`. No remote `rm` runs before it.
        decl.gated_steps = Some(vec![core::REMOVE_STEP.to_string()]);
        decl
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let parsed = core::op_input(&input).map_err(gerr)?;
        if ctx.in_job() {
            return run_remove_job(ctx, &parsed);
        }

        // Same fail-fast as install: an unknown VPS must not submit a
        // doomed job a human would have to approve before it fails.
        cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id }))?;

        let job_id = ctx.job_submit("clis.remove", input, true)?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The `in_job` path of `clis.remove` — the guest twin of
/// `RemoveJob::run`: log what's about to go, park at the approval
/// gate, then teardown script → re-probe → row rewrite, in that
/// order, so the row only ever describes observed remote reality.
fn run_remove_job(ctx: &PluginCtx, input: &core::OpInput) -> Result<Value, GuestError> {
    let vps_id = input.vps_id;
    let tool = input.tool;

    // Say what's about to go — a best-effort row read names the
    // recorded version; the read failing can't block a teardown.
    let stored = match cap(ctx, "inventory.clis.get", json!({ "vps_id": vps_id })) {
        Ok(out) if !out["record"].is_null() => Some(out["record"].clone()),
        _ => None,
    };
    let what = stored
        .as_ref()
        .and_then(|r| r["tools"].as_array())
        .into_iter()
        .flatten()
        .find(|t| t["name"].as_str() == Some(tool.name))
        .and_then(|t| t["version"].as_str())
        .map(|v| format!("{v} — "))
        .unwrap_or_default();
    ctx.log(&format!(
        "clis.remove on vps {vps_id} — removing {} ({what}{})",
        tool.name, tool.binary,
    ));

    // The approval gate — no remote `rm` may run before this line.
    ctx.job_checkpoint(core::REMOVE_STEP)?;

    // The generated teardown crosses as base64 on bash's stdin —
    // guarded and always-exit-0, so a nonzero exit means the
    // transport or bash itself broke, not "nothing to remove".
    let script = core::remove_script(tool);
    let out = exec(ctx, vps_id, input.user.as_deref(), &script_cmd(&script))?;
    if out["exit_code"].as_i64() != Some(0) {
        return Err(internal(format!(
            "remove script failed (exit {}): {}",
            out["exit_code"],
            clip(out["stderr"].as_str().unwrap_or_default())
        )));
    }
    let report = out["stdout"].as_str().unwrap_or_default().trim();
    if !report.is_empty() {
        ctx.log(&clip(report));
    }

    // Re-probe the one tool: the row is rewritten to what the box
    // reports — a surviving binary (one outside the managed prefix)
    // stays recorded, with its fresh version.
    let probe = exec(
        ctx,
        vps_id,
        input.user.as_deref(),
        &script_cmd(&core::probe_one(tool)),
    )?;
    if probe["exit_code"].as_i64() != Some(0) {
        return Err(internal(format!(
            "re-probe failed (exit {}): {}",
            probe["exit_code"],
            clip(probe["stderr"].as_str().unwrap_or_default())
        )));
    }
    let probed = core::probe_one_result(probe["stdout"].as_str().unwrap_or_default());
    let (installed, version) = match probed {
        Some(version) => (true, version),
        None => (false, None),
    };
    if installed {
        ctx.log(&format!(
            "{} is still present on the box — a binary outside the managed prefix survived the teardown",
            tool.binary
        ));
    }

    // The row only changes after the remote state it describes was
    // observed — it must never claim a teardown that didn't happen.
    // `merge_tool` folds this tool's re-probe in atomically — the
    // `stored` snapshot above feeds the log line only, so a sibling
    // tool written while the job parked at the gate is never erased.
    cap(
        ctx,
        "inventory.clis.merge_tool",
        json!({
            "vps_id": vps_id,
            "tool": tool.name,
            "installed": installed,
            "version": version.clone(),
        }),
    )?;
    ctx.log("clis row updated");

    Ok(json!({
        "vps_id": vps_id,
        "tool": tool.name,
        "installed": installed,
        "version": version,
    }))
}

fn manifest() -> PluginManifest {
    PluginManifest {
        abi: ABI_VERSION,
        id: "clis".to_string(),
        name: "Remotease CLIs".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: Vec::new(), // plugin_main! fills this from decls
        // Exactly the set the guest calls — nothing ambient.
        required_caps: [
            "ssh.exec",
            "ssh.probe",
            "inventory.vps.get",
            "inventory.clis.get",
            "inventory.clis.set",
            "inventory.clis.merge_tool",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
    }
}

plugin_main!(manifest(), [List, Install, Upgrade, Remove]);

fn main() {}

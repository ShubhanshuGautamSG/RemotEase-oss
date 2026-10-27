//! `dev` as a wasm32-wasip1 plugin — the same six capabilities the
//! in-tree registration provides (`dev.setup`, `dev.status`, `dev.open`,
//! `dev.close`, `dev.remote_ssh`, `dev.uninstall`), identical names,
//! schemas, flags, and outputs.
//!
//! The guest has no filesystem, no network, and no ambient authority:
//! every platform touch is a `remotease.cap_call` into the platform
//! primitives (`ssh.*`, `inventory.vps.*`, `inventory.dev.*`,
//! `vps.profile.write`), all declared in the manifest's `required_caps`
//! and carried under the caller's actor by the host. `dev.setup` and
//! `dev.uninstall` submit themselves as durable jobs via `job_submit`
//! and, when re-invoked inside those jobs, run the install/teardown
//! with `cap_call` — `dev.uninstall` parks at `job_checkpoint`
//! `uninstall` before any remote `rm`, exactly like the native
//! `UninstallJob`'s `destructive_steps`. The code-server download runs
//! on the VPS via `ssh.exec`; the guest (and host) never fetch it.
//!
//! Pure logic — input parsing, release spec, generated script text,
//! status parsing, caller-facing URLs, schemas — is shared verbatim
//! with the native impls via [`remotease_app_dev::core`], so the two
//! shells cannot drift.
//!
//! Build: `cargo build -p remotease-app-dev --bin dev_plugin
//! --target wasm32-wasip1`; install: `remotease plugins install
//! target/…/dev_plugin.wasm`.

use remotease_app_dev::core::{self, CoreError};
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

/// `ssh.exec` that must exit 0 — the reply is passed through on success
/// so callers can read stdout.
fn exec_ok(
    ctx: &PluginCtx,
    vps_id: i64,
    user: Option<&str>,
    cmd: &str,
) -> Result<Value, GuestError> {
    let out = exec(ctx, vps_id, user, cmd)?;
    if out["exit_code"].as_i64() != Some(0) {
        return Err(internal(format!(
            "{cmd} failed (exit {}): {}",
            out["exit_code"],
            clip(out["stderr"].as_str().unwrap_or_default())
        )));
    }
    Ok(out)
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

/// `dev.setup` — a non-job invoke submits itself as a durable job
/// (`job_submit`, *not* approval-gated: it installs software the caller
/// asked for and spends/destroys nothing); the runner then re-invokes
/// this capability with `in_job` set and the install runs here — the
/// guest twin of `SetupCapability`/`SetupJob`.
#[derive(Default)]
struct Setup;

impl PluginCapability for Setup {
    fn decl() -> PluginCapabilityDecl {
        decl_of("dev.setup", core::schema::setup(), LONG_RUNNING)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let parsed = core::setup_input(&input).map_err(gerr)?;
        if ctx.in_job() {
            return run_setup_job(ctx, &parsed);
        }

        // Same fail-fast as native: an unknown VPS errors now rather
        // than inside a doomed job.
        cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id }))?;

        let job_id = ctx.job_submit("dev.setup", input, false)?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The version the install record and job log carry — the pinned
/// release by default, or what a `release_url` override names.
fn version_label(input: &core::SetupInput) -> &str {
    match &input.release_url {
        Some(url) => core::release_version(url),
        None => core::CODE_SERVER_VERSION,
    }
}

/// The `in_job` path of `dev.setup` — the guest twin of `SetupJob::run`:
/// any failure past the row lookup lands a `failed` install row so
/// `dev.status` shows the attempt — except when a prior `installed` row
/// exists: a failed reinstall preserves the working service's record.
fn run_setup_job(ctx: &PluginCtx, input: &core::SetupInput) -> Result<Value, GuestError> {
    // The row must still exist — the box may have been removed between
    // submission and run.
    cap(ctx, "inventory.vps.get", json!({ "id": input.vps_id }))?;
    match install(ctx, input) {
        Ok(out) => Ok(out),
        Err(e) => {
            // Same as native: a repeat setup that fails keeps a prior
            // `installed` row — but only when the recorded release
            // verifiably still serves the port. The failed attempt may
            // have already deleted the release dir (`rm -rf` before
            // extraction) or repointed the launcher, and an `installed`
            // row for a dead release would make `dev.open` lie.
            let prior = cap(ctx, "inventory.dev.get", json!({ "vps_id": input.vps_id }))
                .ok()
                .map(|out| out["install"].clone());
            let prior_installed =
                prior.as_ref().and_then(|i| i["status"].as_str()) == Some("installed");
            if prior_installed {
                let release_dir = prior
                    .as_ref()
                    .and_then(|i| i["release_dir"].as_str().map(str::to_owned));
                let still_serves = match release_dir.as_deref() {
                    Some(dir) => match core::verify_release_cmd(core::REMOTE_PORT, dir) {
                        Ok(cmd) => exec(ctx, input.vps_id, input.user.as_deref(), &cmd)
                            .map(|o| o["exit_code"].as_i64() == Some(0))
                            .unwrap_or(false),
                        Err(_) => false,
                    },
                    None => false,
                };
                if still_serves {
                    ctx.log("prior installed row preserved — this attempt failed");
                    return Err(e);
                }
                ctx.log(
                    "prior installed release no longer serves — recording this attempt as failed",
                );
            }
            // The row records the attempt. If that write itself fails,
            // the job log keeps it visible — never a silent drop.
            if let Err(set_err) = cap(
                ctx,
                "inventory.dev.set",
                json!({
                    "install": core::install_record(
                        input.vps_id,
                        input.workspace.as_deref(),
                        "failed",
                        version_label(input),
                        None,
                    )
                }),
            ) {
                ctx.log(&format!(
                    "failed to record the failed install row: {set_err}"
                ));
            }
            Err(e)
        }
    }
}

/// The guest twin of `SetupJob::install`: probe → `uname -m` → arch →
/// the generated install script (base64'd to `bash`'s stdin — the
/// download runs on the box) → verify → `inventory.dev.set`.
fn install(ctx: &PluginCtx, input: &core::SetupInput) -> Result<Value, GuestError> {
    ctx.log(&format!("dev.setup on vps {}", input.vps_id));

    // The box must answer before anything runs on it. A transport error
    // (e.g. a host-key change) propagates; a clean "unreachable" verdict
    // — or the row having vanished — is an input problem.
    match cap(ctx, "ssh.probe", json!({ "vps_id": input.vps_id })) {
        Ok(out) if out["reachable"].as_bool() == Some(true) => {}
        Ok(_) | Err(GuestError::NotFound) => {
            // "box unreachable — provision/import first"
            return Err(GuestError::InvalidInput);
        }
        Err(e) => return Err(e),
    }

    let arch_out = exec_ok(ctx, input.vps_id, input.user.as_deref(), "uname -m")?;
    let arch = core::detect_arch(arch_out["stdout"].as_str().unwrap_or_default()).map_err(gerr)?;
    let version = version_label(input);
    let url = match &input.release_url {
        Some(url) => url.clone(),
        None => core::release_url(&core::ReleaseSpec {
            version: version.to_string(),
            arch: arch.to_string(),
        }),
    };
    ctx.log(&format!("installing code-server {version} ({arch})"));

    // The generated script crosses as base64 on bash's stdin — the
    // download and service setup all run on the box, in one exec.
    let script = core::install_script(&url, core::REMOTE_PORT).map_err(gerr)?;
    let out = exec(
        ctx,
        input.vps_id,
        input.user.as_deref(),
        &core::script_cmd(&script),
    )?;
    if out["exit_code"].as_i64() != Some(0) {
        return Err(internal(format!(
            "install script failed (exit {}): {}",
            out["exit_code"],
            clip(out["stderr"].as_str().unwrap_or_default())
        )));
    }
    let release_dir = core::parse_release_dir(out["stdout"].as_str().unwrap_or_default());
    if release_dir.is_none() {
        ctx.log(
            "install script reported no release-dir — reinstall verification won't be possible",
        );
    }

    // Verify: pgrep is the hard check; the healthz curl only logs — a
    // fresh box may still be booting the service.
    let verify = exec(
        ctx,
        input.vps_id,
        input.user.as_deref(),
        &core::verify_cmd(core::REMOTE_PORT),
    )?;
    let status = core::status_parse(
        verify["stdout"].as_str().unwrap_or_default(),
        verify["exit_code"].as_i64() == Some(0),
    );
    if !status.running {
        return Err(internal("verification failed: code-server is not running"));
    }
    if !status.listening {
        ctx.log("healthz not answering yet — the service may still be booting");
    }

    cap(
        ctx,
        "inventory.dev.set",
        json!({
            "install": core::install_record(
                input.vps_id,
                input.workspace.as_deref(),
                "installed",
                version,
                release_dir.as_deref(),
            )
        }),
    )?;
    ctx.log("code-server installed");
    Ok(json!({
        "vps_id": input.vps_id,
        "installed": true,
    }))
}

/// `dev.status` — the install row + a live `pgrep`/`healthz` probe +
/// the managed forward read *without* side effects
/// (`ssh.forward_status`, never `ssh.forward` — a status call describes
/// state, it must not create it). The guest twin of `StatusCapability`.
#[derive(Default)]
struct Status;

impl PluginCapability for Status {
    fn decl() -> PluginCapabilityDecl {
        decl_of("dev.status", core::schema::status(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let vps_id = core::vps_id(&input).map_err(gerr)?;
        let out = cap(ctx, "inventory.dev.get", json!({ "vps_id": vps_id }))?;
        let install = out["install"].clone();

        // Never installed: the row is the app's source of truth — no
        // probe, no forward, no reason to SSH into the box at all.
        if install.is_null() {
            return Ok(json!({
                "install": Value::Null,
                "running": false,
                "listening": false,
                "forward": Value::Null,
            }));
        }

        // Best-effort probe: a dead box reports `running:false`, not a
        // status error.
        let probe = exec(ctx, vps_id, None, &core::verify_cmd(core::REMOTE_PORT));
        let status = match probe {
            Ok(out) => core::status_parse(
                out["stdout"].as_str().unwrap_or_default(),
                out["exit_code"].as_i64() == Some(0),
            ),
            Err(_) => core::DevStatus {
                running: false,
                listening: false,
            },
        };

        let forward = match cap(
            ctx,
            "ssh.forward_status",
            json!({ "vps_id": vps_id, "remote_port": core::REMOTE_PORT }),
        ) {
            Ok(out) => out["forward"].clone(),
            Err(_) => Value::Null,
        };

        Ok(json!({
            "install": install,
            "running": status.running,
            "listening": status.listening,
            "forward": forward,
        }))
    }
}

/// `dev.open` — requires an `installed` row, then opens (or reuses) the
/// managed `ssh.forward` loopback tunnel. Runs outside a job
/// deliberately: a loopback tunnel mutates no remote state and destroys
/// nothing, unlike the job-scoped `provider.create` lifecycle caps. The
/// guest twin of `OpenCapability`.
#[derive(Default)]
struct Open;

impl PluginCapability for Open {
    fn decl() -> PluginCapabilityDecl {
        decl_of("dev.open", core::schema::open(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let parsed = core::open_input(&input).map_err(gerr)?;

        // Only a completed install is openable — a `failed` row or no
        // row means the port serves nothing. ("run dev.setup first")
        let out = cap(ctx, "inventory.dev.get", json!({ "vps_id": parsed.vps_id }))?;
        let install = &out["install"];
        if install["status"].as_str() != Some("installed") {
            return Err(GuestError::InvalidInput);
        }

        let fwd = cap(
            ctx,
            "ssh.forward",
            json!({ "vps_id": parsed.vps_id, "remote_port": core::REMOTE_PORT }),
        )?;
        let local_port = fwd["local_port"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| internal("ssh.forward reply missing local_port"))?;

        // An explicit workspace wins; the install row's stored path is
        // the fallback `dev.setup` recorded it for — re-validated before
        // it reaches the URL.
        let workspace = parsed.workspace.or_else(|| core::row_workspace(install));
        Ok(json!({
            "url": core::open_url(local_port, workspace.as_deref()),
            "local_port": local_port,
        }))
    }
}

/// `dev.close` — `ssh.forward_stop` for the box's dev port. Idempotent:
/// `stopped:0` is a clean answer. The guest twin of `CloseCapability`.
#[derive(Default)]
struct Close;

impl PluginCapability for Close {
    fn decl() -> PluginCapabilityDecl {
        decl_of("dev.close", core::schema::close(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let vps_id = core::vps_id(&input).map_err(gerr)?;
        let out = cap(
            ctx,
            "ssh.forward_stop",
            json!({ "vps_id": vps_id, "remote_port": core::REMOTE_PORT }),
        )?;
        Ok(json!({ "stopped": out["stopped"] }))
    }
}

/// `dev.remote_ssh` — an idempotent `vps.profile.write` plus the
/// `vscode://` deep link naming the profile's `remotease-<name>` alias.
/// The guest twin of `RemoteSshCapability`.
#[derive(Default)]
struct RemoteSsh;

impl PluginCapability for RemoteSsh {
    fn decl() -> PluginCapabilityDecl {
        decl_of("dev.remote_ssh", core::schema::remote_ssh(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        // Same `{vps_id, workspace?}` shape as dev.open.
        let parsed = core::open_input(&input).map_err(gerr)?;

        let written = cap(ctx, "vps.profile.write", json!({ "vps_id": parsed.vps_id }))?;
        let alias = written["host"]
            .as_str()
            .ok_or_else(|| internal("vps.profile.write reply missing host"))?;

        // As with dev.open: explicit input first, the install row's
        // stored workspace otherwise — re-validated before it lands
        // verbatim in the deep link. The row is optional: Remote-SSH
        // works on a box that never ran dev.setup.
        let workspace = match parsed.workspace {
            Some(w) => Some(w),
            None => {
                let out = cap(ctx, "inventory.dev.get", json!({ "vps_id": parsed.vps_id }))?;
                core::row_workspace(&out["install"])
            }
        };

        Ok(json!({
            "alias": alias,
            "url": core::remote_ssh_url(alias, workspace.as_deref()),
        }))
    }
}

/// `dev.uninstall` — a non-job invoke submits itself as a durable,
/// approval-gated job; re-invoked inside the job it runs the teardown
/// only past the `uninstall` `job_checkpoint`. The guest twin of
/// `UninstallCapability`/`UninstallJob` — `market.destroy`'s shape.
#[derive(Default)]
struct Uninstall;

impl PluginCapability for Uninstall {
    fn decl() -> PluginCapabilityDecl {
        let mut decl = decl_of(
            "dev.uninstall",
            core::schema::uninstall(),
            FlagsDecl {
                destructive: true,
                human_only: false,
                long_running: true,
            },
        );
        // The approval gate — declared here so the host-side job
        // handler parks at `job_checkpoint` exactly like the native
        // `destructive_steps`. No remote `rm` runs before it.
        decl.gated_steps = Some(vec![core::UNINSTALL_STEP.to_string()]);
        decl
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let parsed = core::uninstall_input(&input).map_err(gerr)?;
        if ctx.in_job() {
            return run_uninstall_job(ctx, &parsed);
        }

        // Same fail-fast as native: an unknown VPS must not submit a
        // doomed job a human would have to approve before it fails.
        cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id }))?;

        let job_id = ctx.job_submit("dev.uninstall", input, true)?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The `in_job` path of `dev.uninstall` — the guest twin of
/// `UninstallJob::run`: log what's about to go, park at the approval
/// gate, then teardown script → forward stop (best-effort) → row
/// removal, in that order, so the row only disappears after the remote
/// state it describes does.
fn run_uninstall_job(ctx: &PluginCtx, input: &core::UninstallInput) -> Result<Value, GuestError> {
    // Say what's about to go — a best-effort row read names the
    // installed version; the read failing can't block a teardown.
    let what = match cap(ctx, "inventory.dev.get", json!({ "vps_id": input.vps_id })) {
        Ok(out) => match out["install"]["version"].as_str() {
            Some(version) => format!("code-server {version}"),
            None => "code-server".to_string(),
        },
        Err(_) => "code-server".to_string(),
    };
    ctx.log(&format!(
        "dev.uninstall on vps {} — removing {what}, its service or supervisor, the box's forwards, and the install row",
        input.vps_id
    ));

    // The approval gate — no remote `rm` may run before this line.
    ctx.job_checkpoint(core::UNINSTALL_STEP)?;

    // The generated script crosses as base64 on bash's stdin — same
    // transport as the install script.
    let script = core::uninstall_script(core::REMOTE_PORT);
    let out = exec(
        ctx,
        input.vps_id,
        input.user.as_deref(),
        &core::script_cmd(&script),
    )?;
    if out["exit_code"].as_i64() != Some(0) {
        return Err(internal(format!(
            "uninstall script failed (exit {}): {}",
            out["exit_code"],
            clip(out["stderr"].as_str().unwrap_or_default())
        )));
    }
    // The script's own report of what it removed is the job's record of
    // the teardown.
    let report = out["stdout"].as_str().unwrap_or_default().trim();
    if !report.is_empty() {
        ctx.log(&clip(report));
    }

    // Best-effort: the forward dies with the teardown anyway, so a
    // failure here is logged, never fatal — but never dropped silently.
    match cap(ctx, "ssh.forward_stop", json!({ "vps_id": input.vps_id })) {
        Ok(out) => ctx.log(&format!(
            "forward stop: {} stopped",
            out["stopped"].as_i64().unwrap_or(0)
        )),
        Err(e) => ctx.log(&format!("forward stop failed: {e}")),
    }

    // Last: the row only leaves after the remote state it described is
    // gone — it must never claim a teardown that didn't happen.
    let out = cap(
        ctx,
        "inventory.dev.remove",
        json!({ "vps_id": input.vps_id }),
    )?;
    ctx.log("install row removed");
    Ok(json!({
        "vps_id": input.vps_id,
        "removed": out["removed"].as_bool().unwrap_or(false),
    }))
}

fn manifest() -> PluginManifest {
    PluginManifest {
        abi: ABI_VERSION,
        id: "dev".to_string(),
        name: "Remotease Dev".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: Vec::new(), // plugin_main! fills this from decls
        // Exactly the set the guest calls — nothing ambient.
        required_caps: [
            "ssh.exec",
            "ssh.probe",
            "ssh.forward",
            "ssh.forward_status",
            "ssh.forward_stop",
            "inventory.vps.get",
            "inventory.dev.get",
            "inventory.dev.set",
            "inventory.dev.remove",
            "vps.profile.write",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
    }
}

plugin_main!(
    manifest(),
    [Setup, Status, Open, Close, RemoteSsh, Uninstall]
);

fn main() {}

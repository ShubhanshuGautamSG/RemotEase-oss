//! `vps` as a wasm32-wasip1 plugin — the same five capabilities the
//! in-tree registration provides (`vps.list`, `vps.import`, `vps.probe`,
//! `vps.harden`, `vps.profile.write`), identical names, schemas, flags,
//! and outputs.
//!
//! The guest has no filesystem, no network, and no ambient authority:
//! every platform touch is a `remotease.cap_call` into the platform
//! primitives (`ssh.exec`/`ssh.probe`, `secrets.put`/`secrets.new_key`,
//! `inventory.vps.*`, `sys.managed_file.write`/`sys.keyfile.write`), all
//! declared in the manifest's `required_caps` and carried under the
//! caller's actor by the host. `vps.harden` submits itself as a durable
//! job via `job_submit` and, when re-invoked inside that job, runs the
//! recipe with `job_checkpoint` gating `lockout` behind approval.
//!
//! Pure logic — input parsing, probe parsing, the ssh_config fragment,
//! recipe render, schemas — is shared verbatim with the native impls via
//! [`remotease_app_vps::core`] and the `remotease_recipes` engine, so
//! the two shells cannot drift.
//!
//! Build: `cargo build -p remotease-app-vps --bin vps_plugin --target
//! wasm32-wasip1`; install: `remotease plugins install target/…/vps_plugin.wasm`.

use remotease_app_vps::core::{self, CoreError};
use remotease_recipes::{Recipe, RenderedStep, Vars};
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

/// The three probe commands via `ssh.exec` → [`core::ProbeReport`] —
/// `uname -sm` required, the extras best-effort.
fn probe_box(ctx: &PluginCtx, vps_id: i64) -> Result<core::ProbeReport, GuestError> {
    let uname_out = cap(
        ctx,
        "ssh.exec",
        json!({ "vps_id": vps_id, "cmd": "uname -sm" }),
    )?;
    let uname = core::uname_from_exec(&uname_out).map_err(gerr)?;
    let os_release = cap(
        ctx,
        "ssh.exec",
        json!({ "vps_id": vps_id, "cmd": "cat /etc/os-release" }),
    )
    .ok();
    let ss = cap(
        ctx,
        "ssh.exec",
        json!({ "vps_id": vps_id, "cmd": "ss -tln" }),
    )
    .ok();
    Ok(core::probe_report(uname, os_release.as_ref(), ss.as_ref()))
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

/// `vps.import` — `secrets.put` the root password, `inventory.vps.add`
/// the row, probe over password auth. Failure keeps the row flagged
/// `unreachable`, identical to the native flow.
#[derive(Default)]
struct Import;

impl PluginCapability for Import {
    fn decl() -> PluginCapabilityDecl {
        decl_of("vps.import", core::schema::import(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let parsed = core::import_input(&input).map_err(gerr)?;

        let put = cap(
            ctx,
            "secrets.put",
            json!({ "kind": "password", "value": parsed.root_password }),
        )?;
        let password_ref = put["ref"]
            .as_str()
            .ok_or_else(|| internal("secrets.put reply missing ref"))?;

        let row = cap(
            ctx,
            "inventory.vps.add",
            json!({
                "name": parsed.name,
                "provider": null,
                "ip": parsed.ip,
                "ssh_port": parsed.ssh_port,
                "ssh_user": "root",
                "password_ref": password_ref,
            }),
        )?;
        let vps_id = row["id"]
            .as_i64()
            .ok_or_else(|| internal("inventory.vps.add reply missing id"))?;

        match probe_box(ctx, vps_id) {
            Ok(report) => {
                let row = cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": vps_id, "status": "reachable" }),
                )?;
                Ok(json!({ "vps": row, "probe": report.to_json() }))
            }
            Err(e) => {
                let _ = cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": vps_id, "status": "unreachable" }),
                );
                Err(internal(format!(
                    "vps {vps_id} recorded but unreachable: {e}"
                )))
            }
        }
    }
}

/// `vps.probe` — re-run the reachability probe and refresh status,
/// echoing the row's stored host-key fingerprint. The pin only rotates
/// through `inventory.vps.set_host_key`.
#[derive(Default)]
struct Probe;

impl PluginCapability for Probe {
    fn decl() -> PluginCapabilityDecl {
        decl_of("vps.probe", core::schema::probe(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let vps_id = core::vps_id(&input).map_err(gerr)?;
        cap(ctx, "inventory.vps.get", json!({ "id": vps_id }))?;

        match probe_box(ctx, vps_id) {
            Ok(report) => {
                cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": vps_id, "status": "reachable" }),
                )?;
                let row = cap(ctx, "inventory.vps.get", json!({ "id": vps_id }))?;
                Ok(json!({
                    "vps_id": vps_id,
                    "status": "reachable",
                    "host_key_fp": row["host_key_fp"],
                    "uname": report.uname,
                    "distro_id": report.distro_id,
                    "listening_ports": report.listening_ports,
                }))
            }
            Err(e) => {
                let _ = cap(
                    ctx,
                    "inventory.vps.set_status",
                    json!({ "id": vps_id, "status": "unreachable" }),
                );
                Err(internal(format!("vps {vps_id} unreachable: {e}")))
            }
        }
    }
}

/// `vps.list` — `inventory.vps.list` wrapped in the app's `{vps: …}`
/// envelope.
#[derive(Default)]
struct List;

impl PluginCapability for List {
    fn decl() -> PluginCapabilityDecl {
        decl_of("vps.list", core::schema::list(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, _input: Value) -> Result<Value, GuestError> {
        let rows = cap(ctx, "inventory.vps.list", json!({}))?;
        if !rows.is_array() {
            return Err(internal("inventory.vps.list reply was not an array"));
        }
        Ok(json!({ "vps": rows }))
    }
}

/// `vps.list_users` — `getent passwd` over `ssh.exec`, parsed/filtered by
/// the shared [`core::parse_passwd`].
#[derive(Default)]
struct ListUsers;

impl PluginCapability for ListUsers {
    fn decl() -> PluginCapabilityDecl {
        decl_of("vps.list_users", core::schema::list_users(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let vps_id = core::vps_id(&input).map_err(gerr)?;
        let row = cap(ctx, "inventory.vps.get", json!({ "id": vps_id }))?;
        let ssh_user = row["ssh_user"]
            .as_str()
            .ok_or_else(|| internal("inventory.vps.get reply missing ssh_user"))?;
        let out = cap(
            ctx,
            "ssh.exec",
            json!({ "vps_id": vps_id, "cmd": "getent passwd" }),
        )?;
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

/// `vps.user_credentials.add` — seal via `secrets.put`, store the ref via
/// `inventory.vps_user_credentials.put`.
#[derive(Default)]
struct UserCredentialsAdd;

impl PluginCapability for UserCredentialsAdd {
    fn decl() -> PluginCapabilityDecl {
        decl_of(
            "vps.user_credentials.add",
            core::schema::user_credentials_add(),
            NO_FLAGS,
        )
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let vps_id = core::vps_id(&input).map_err(gerr)?;
        let user = input["os_user"]
            .as_str()
            .ok_or(GuestError::InvalidInput)?
            .to_string();
        let kind = input["kind"]
            .as_str()
            .ok_or(GuestError::InvalidInput)?
            .to_string();
        let value = input["value"]
            .as_str()
            .ok_or(GuestError::InvalidInput)?
            .to_string();

        let mut put_input = json!({ "kind": kind, "value": value });
        if let Some(p) = input.get("passphrase").and_then(Value::as_str) {
            put_input["passphrase"] = json!(p);
        }
        let put = cap(ctx, "secrets.put", put_input)?;
        let secret_ref = put["ref"]
            .as_str()
            .ok_or_else(|| internal("secrets.put reply missing ref"))?;

        let mut creds_input = json!({ "vps_id": vps_id, "os_user": user });
        if kind == "key" {
            creds_input["key_ref"] = json!(secret_ref);
        } else {
            creds_input["password_ref"] = json!(secret_ref);
        }
        cap(ctx, "inventory.vps_user_credentials.put", creds_input)?;

        Ok(json!({ "os_user": user, "kind": kind }))
    }
}

/// `vps.user_credentials.list` — `{os_user, kind}` only, never a ref.
#[derive(Default)]
struct UserCredentialsList;

impl PluginCapability for UserCredentialsList {
    fn decl() -> PluginCapabilityDecl {
        decl_of(
            "vps.user_credentials.list",
            core::schema::user_credentials_list(),
            NO_FLAGS,
        )
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let vps_id = core::vps_id(&input).map_err(gerr)?;
        let out = cap(
            ctx,
            "inventory.vps_user_credentials.list",
            json!({ "vps_id": vps_id }),
        )?;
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

/// `vps.user_credentials.remove` — clears a per-user credential row.
#[derive(Default)]
struct UserCredentialsRemove;

impl PluginCapability for UserCredentialsRemove {
    fn decl() -> PluginCapabilityDecl {
        decl_of(
            "vps.user_credentials.remove",
            core::schema::user_credentials_remove(),
            NO_FLAGS,
        )
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let vps_id = core::vps_id(&input).map_err(gerr)?;
        let user = input["os_user"]
            .as_str()
            .ok_or(GuestError::InvalidInput)?
            .to_string();
        cap(
            ctx,
            "inventory.vps_user_credentials.remove",
            json!({ "vps_id": vps_id, "os_user": user }),
        )?;
        Ok(json!({}))
    }
}

/// `vps.harden` — a non-job invoke submits itself as a durable job
/// (`job_submit`, approval required unless `dry_run`); the runner then
/// re-invokes this capability with `in_job` set, and the recipe runs
/// here with `job_checkpoint` gating the `lockout` step.
#[derive(Default)]
struct Harden;

impl PluginCapability for Harden {
    fn decl() -> PluginCapabilityDecl {
        let mut decl = decl_of(
            "vps.harden",
            core::schema::harden(),
            FlagsDecl {
                destructive: true,
                human_only: false,
                long_running: true,
            },
        );
        // The recipe's destructive steps are the approval gates — declared
        // here so the host-side job handler parks at `job_checkpoint`
        // exactly like the native `destructive_steps`.
        decl.gated_steps = core::ubuntu_harden_recipe()
            .ok()
            .map(|r| core::gated_steps(&r));
        decl
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let parsed = core::harden_input(&input).map_err(gerr)?;
        if ctx.in_job() {
            return run_job(ctx, &parsed);
        }
        // Same fail-fast as native: an unknown VPS or unreadable recipe
        // errors now rather than inside a doomed job.
        cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id }))?;
        core::ubuntu_harden_recipe().map_err(gerr)?;

        let job_id = ctx.job_submit("vps.harden", input, !parsed.dry_run)?;
        Ok(json!({ "job_id": job_id }))
    }
}

/// The `in_job` path of `vps.harden` — the guest twin of `HardenJob::run`.
fn run_job(ctx: &PluginCtx, input: &core::HardenInput) -> Result<Value, GuestError> {
    let vps = cap(ctx, "inventory.vps.get", json!({ "id": input.vps_id }))
        .map_err(|e| internal(format!("vps {}: {e}", input.vps_id)))?;
    let recipe = core::ubuntu_harden_recipe().map_err(gerr)?;
    let vps_name = vps["name"].as_str().unwrap_or("").to_string();
    let vps_port = vps["ssh_port"].as_u64().unwrap_or(0) as u16;
    let prior_status = vps["status"].clone();

    if input.dry_run {
        let mut vars = Vars::new();
        vars.insert("name", vps_name);
        vars.insert("user", core::DEPLOY_USER);
        vars.insert("ssh_port", vps_port.to_string());
        vars.insert("pubkey", core::DRY_RUN_PUBKEY);
        let steps = recipe.render_for_log(&vars);
        return Ok(json!({
            "dry_run": true,
            "recipe": recipe.name,
            "version": recipe.version,
            "checksum": recipe.checksum,
            "steps": core::steps_json(&steps),
        }));
    }

    cap(
        ctx,
        "inventory.vps.set_status",
        json!({ "id": input.vps_id, "status": "hardening" }),
    )
    .map_err(|e| internal(format!("set status: {e}")))?;

    // Any error from here — a step, a checkpoint, the final commit —
    // must restore the pre-run status or the row sits at `hardening`
    // forever.
    match run_recipe(ctx, input, &vps, &recipe) {
        Ok(out) => Ok(out),
        Err(e) => {
            let _ = cap(
                ctx,
                "inventory.vps.set_status",
                json!({ "id": input.vps_id, "status": prior_status }),
            );
            Err(e)
        }
    }
}

/// Everything after the `hardening` status flip: the deploy keypair,
/// the rendered recipe (checkpoints + steps), and the final
/// credential/status commit. Errors propagate to `run_job`, which
/// restores the prior status.
fn run_recipe(
    ctx: &PluginCtx,
    input: &core::HardenInput,
    vps: &Value,
    recipe: &Recipe,
) -> Result<Value, GuestError> {
    ctx.log(&format!(
        "hardening vps {} with recipe {}@{} ({})",
        input.vps_id, recipe.name, recipe.version, recipe.checksum
    ));

    // Generate the post-harden login inside `secrets.new_key`: the
    // private half is sealed as an opaque ref and never enters the guest.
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

    let mut vars = Vars::new();
    vars.insert("name", vps["name"].as_str().unwrap_or("").to_string());
    vars.insert("user", core::DEPLOY_USER);
    vars.insert(
        "ssh_port",
        (vps["ssh_port"].as_u64().unwrap_or(0) as u16).to_string(),
    );
    vars.insert("pubkey", pubkey);
    let rendered = recipe.render_for_exec(&vars, &remotease_recipes::Vars::new());

    let mut steps_run: Vec<String> = Vec::new();
    for step in &rendered {
        ctx.job_checkpoint(&step.name)?;
        if step.name == core::VERIFY_STEP {
            verify_new_login(ctx, input.vps_id, vps, &key_ref)
        } else {
            exec_step(ctx, input.vps_id, step)
        }?;
        steps_run.push(step.name.clone());
    }

    // The recipe ran clean — `lockout` has disabled the old path, so
    // commit the verified deploy+key identity to the row and mark the
    // box hardened.
    cap(
        ctx,
        "inventory.vps.set_credentials",
        json!({ "id": input.vps_id, "ssh_user": core::DEPLOY_USER, "key_ref": key_ref }),
    )
    .map_err(|e| internal(format!("set credentials: {e}")))?;
    cap(
        ctx,
        "inventory.vps.set_status",
        json!({ "id": input.vps_id, "status": "hardened" }),
    )
    .map_err(|e| internal(format!("set status: {e}")))?;
    ctx.log("hardened");
    Ok(json!({
        "vps_id": input.vps_id,
        "hardened": true,
        "user": core::DEPLOY_USER,
        "key_ref": key_ref,
        "steps_run": steps_run,
    }))
}

/// One rendered step via `ssh.exec` — `check`, `run`, `verify`; a
/// non-zero exit anywhere the step requires success aborts the job.
fn exec_step(ctx: &PluginCtx, vps_id: i64, step: &RenderedStep) -> Result<(), GuestError> {
    if step.run.is_empty() {
        ctx.log(&format!("{}: no remote command", step.name));
        return Ok(());
    }
    if let Some(check) = &step.check {
        let out = cap(ctx, "ssh.exec", json!({ "vps_id": vps_id, "cmd": check }))?;
        if out["exit_code"].as_i64() == Some(0) {
            ctx.log(&format!("{}: already applied", step.name));
            return Ok(());
        }
    }
    let out = cap(
        ctx,
        "ssh.exec",
        json!({ "vps_id": vps_id, "cmd": step.run }),
    )?;
    if out["exit_code"].as_i64() != Some(0) {
        return Err(internal(format!(
            "step {} failed (exit {}): {}",
            step.name,
            out["exit_code"],
            core::clip(out["stderr"].as_str().unwrap_or(""))
        )));
    }
    if let Some(verify) = &step.verify {
        let out = cap(ctx, "ssh.exec", json!({ "vps_id": vps_id, "cmd": verify }))?;
        if out["exit_code"].as_i64() != Some(0) {
            return Err(internal(format!(
                "step {} failed verification (exit {}): {}",
                step.name,
                out["exit_code"],
                core::clip(out["stderr"].as_str().unwrap_or(""))
            )));
        }
    }
    ctx.log(&format!("{}: ok", step.name));
    Ok(())
}

/// The lockout rule: prove the NEW credentials work on a second
/// connection (`ssh.probe` — a fresh connection against the flipped row)
/// before any step may disable the old path. On success the row flips
/// back: `ssh.exec` opens a connection per call with whatever creds the
/// row names, so `lockout` must still run on the old access path. The
/// verified identity is committed once the recipe has run. On failure
/// the row's previous credentials and status are restored, leaving the
/// box exactly as it was.
fn verify_new_login(
    ctx: &PluginCtx,
    vps_id: i64,
    vps: &Value,
    key_ref: &str,
) -> Result<(), GuestError> {
    cap(
        ctx,
        "inventory.vps.set_credentials",
        json!({ "id": vps_id, "ssh_user": core::DEPLOY_USER, "key_ref": key_ref }),
    )
    .map_err(|e| internal(format!("set credentials: {e}")))?;
    ctx.log(&format!(
        "verifying second login as {}",
        core::DEPLOY_USER
    ));

    let probe = cap(ctx, "ssh.probe", json!({ "vps_id": vps_id }));
    let verified = matches!(&probe, Ok(out) if out["reachable"].as_bool() == Some(true));
    // Restore the old access path either way — a verified flip-back is
    // the "return to working creds" case, a failed probe's restore the
    // "stranded creds" case; the row must always name creds that work.
    let restore = cap(
        ctx,
        "inventory.vps.set_credentials",
        json!({
            "id": vps_id,
            "ssh_user": vps["ssh_user"],
            "key_ref": vps["key_ref"],
            "password_ref": vps["password_ref"],
        }),
    );
    if verified {
        restore.map_err(|e| internal(format!("restore credentials: {e}")))?;
        ctx.log("new login verified");
        return Ok(());
    }
    let _ = restore;
    let _ = cap(
        ctx,
        "inventory.vps.set_status",
        json!({ "id": vps_id, "status": vps["status"] }),
    );
    let why = match &probe {
        Ok(out) => out["error"]
            .as_str()
            .unwrap_or("probe reported unreachable")
            .to_string(),
        Err(e) => e.to_string(),
    };
    Err(internal(format!(
        "verify_new_login failed: {why}; the box is still reachable as root — no lockout step ran"
    )))
}

/// `vps.profile.write` — `sys.keyfile.write` materializes the private key
/// (bytes never enter the guest), `sys.managed_file.write` persists the
/// fragment — both confined to the managed subdirs host-side.
#[derive(Default)]
struct ProfileWrite;

impl PluginCapability for ProfileWrite {
    fn decl() -> PluginCapabilityDecl {
        decl_of("vps.profile.write", core::schema::profile_write(), NO_FLAGS)
    }

    fn call(&self, ctx: &PluginCtx, input: Value) -> Result<Value, GuestError> {
        let parsed = core::profile_input(&input).map_err(gerr)?;
        let vps = cap(ctx, "inventory.vps.get", json!({ "id": parsed.vps_id }))?;

        let row_str = |key: &str| -> Result<&str, GuestError> {
            vps[key]
                .as_str()
                .ok_or_else(|| internal(format!("inventory.vps.get reply missing {key}")))
        };
        let host =
            core::host_alias(parsed.alias.as_deref().unwrap_or(row_str("name")?)).map_err(gerr)?;
        let key_ref = vps["key_ref"].as_str();
        let body = core::fragment_body(
            &host,
            row_str("ip")?,
            row_str("ssh_user")?,
            u16::try_from(vps["ssh_port"].as_u64().unwrap_or(0))
                .map_err(|_| internal("inventory.vps.get reply: bad ssh_port"))?,
            key_ref.is_some(),
        );

        // Key file first, then the fragment — matching the native flow.
        let key_path = match key_ref {
            Some(r) => {
                let written = cap(
                    ctx,
                    "sys.keyfile.write",
                    json!({ "secret_ref": r, "name": host }),
                )?;
                Some(
                    written["path"]
                        .as_str()
                        .ok_or_else(|| internal("sys.keyfile.write reply missing path"))?
                        .to_string(),
                )
            }
            None => None,
        };

        let written = cap(
            ctx,
            "sys.managed_file.write",
            json!({
                "path": format!(".ssh/config.d/{host}"),
                "content_b64": b64(&body),
                "mode": "0600",
            }),
        )?;
        let path = written["path"]
            .as_str()
            .ok_or_else(|| internal("sys.managed_file.write reply missing path"))?
            .to_string();

        Ok(json!({
            "vps_id": parsed.vps_id,
            "host": host,
            "path": path,
            "key_path": key_path,
        }))
    }
}

/// base64 — kept local so the guest links no encoder crate beyond the
/// already-present `base64` dep.
fn b64(body: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(body.as_bytes())
}

fn manifest() -> PluginManifest {
    PluginManifest {
        abi: ABI_VERSION,
        id: "vps".to_string(),
        name: "Remotease VPS".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: Vec::new(), // plugin_main! fills this from decls
        required_caps: [
            "ssh.exec",
            "ssh.probe",
            "secrets.put",
            "secrets.new_key",
            "inventory.vps.get",
            "inventory.vps.add",
            "inventory.vps.list",
            "inventory.vps.set_status",
            "inventory.vps.set_credentials",
            "inventory.vps_user_credentials.put",
            "inventory.vps_user_credentials.list",
            "inventory.vps_user_credentials.remove",
            "sys.managed_file.write",
            "sys.keyfile.write",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
    }
}

plugin_main!(
    manifest(),
    [
        Import,
        Probe,
        List,
        ListUsers,
        Harden,
        ProfileWrite,
        UserCredentialsAdd,
        UserCredentialsList,
        UserCredentialsRemove
    ]
);

fn main() {}

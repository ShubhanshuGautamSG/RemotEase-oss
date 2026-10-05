//! `dev.open` / `dev.close` / `dev.remote_ssh` — the reachability caps.
//!
//! `dev.open` turns an installed box into a click target: it requires
//! an `installed` install row (a tunnel to a port nothing serves is a
//! dead URL, so anything else is `invalid_input`) and opens — or
//! reuses — the managed `ssh.forward` loopback tunnel. Its spawn runs
//! outside a job deliberately: a loopback tunnel mutates no remote
//! state and destroys nothing, unlike the job-scoped `provider.create`
//! lifecycle caps.
//!
//! `dev.close` stops the box's forward for the dev port —
//! `ssh.forward_stop` is idempotent, so `stopped:0` is a clean answer.
//!
//! `dev.remote_ssh` is the alternate door for native VS Code users: an
//! idempotent `vps.profile.write` plus a `vscode://` deep link naming
//! the profile's `remotease-<name>` host alias.
//!
//! Every platform touch goes through the registry's primitives — the
//! same hop a wasm plugin's `cap_call` takes.

use async_trait::async_trait;
use remotease_registry::{CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema};
use serde_json::{Value, json};

use crate::core::{self, CoreError};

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

/// `dev.open{vps_id, workspace?} → {url, local_port}` — open (or reuse)
/// the managed `127.0.0.1 → box:8080` tunnel and return the URL
/// code-server answers on. `workspace` overrides the install row's
/// stored one for this link only.
pub struct OpenCapability;

#[async_trait]
impl Capability for OpenCapability {
    fn name(&self) -> &'static str {
        "dev.open"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::open();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        // A loopback tunnel is not destructive — no job gating.
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let parsed = core::open_input(&input).map_err(cerr)?;

        // Only a completed install is openable — a `failed` row or no
        // row means the port serves nothing.
        let out = cap(ctx, "inventory.dev.get", json!({ "vps_id": parsed.vps_id })).await?;
        let install = &out["install"];
        if install["status"].as_str() != Some("installed") {
            return Err(CapabilityError::InvalidInput(
                "run dev.setup first — no installed code-server on this box".to_string(),
            ));
        }

        let fwd = cap(
            ctx,
            "ssh.forward",
            json!({ "vps_id": parsed.vps_id, "remote_port": core::REMOTE_PORT }),
        )
        .await?;
        let local_port = fwd["local_port"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| internal("ssh.forward reply missing local_port"))?;

        // An explicit workspace wins; the install row's stored path is
        // the fallback `dev.setup` recorded it for. The row is
        // re-validated — `inventory.dev.set` stores unchecked text.
        let workspace = parsed.workspace.or_else(|| core::row_workspace(install));
        Ok(json!({
            "url": core::open_url(local_port, workspace.as_deref()),
            "local_port": local_port,
        }))
    }
}

/// `dev.close{vps_id} → {stopped}` — stop the box's forward for the
/// dev port. Idempotent: `stopped:0` means nothing was open.
pub struct CloseCapability;

#[async_trait]
impl Capability for CloseCapability {
    fn name(&self) -> &'static str {
        "dev.close"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::close();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let vps_id = core::vps_id(&input).map_err(cerr)?;
        let out = cap(
            ctx,
            "ssh.forward_stop",
            json!({ "vps_id": vps_id, "remote_port": core::REMOTE_PORT }),
        )
        .await?;
        Ok(json!({ "stopped": out["stopped"] }))
    }
}

/// `dev.remote_ssh{vps_id, workspace?} → {alias, url}` — write the
/// box's ssh_config profile (idempotent) and return the `vscode://`
/// Remote-SSH deep link that opens it. The alias is whatever
/// `vps.profile.write` derived from the box name — `remotease-<name>`.
pub struct RemoteSshCapability;

#[async_trait]
impl Capability for RemoteSshCapability {
    fn name(&self) -> &'static str {
        "dev.remote_ssh"
    }

    fn schema(&self) -> CapabilitySchema {
        let (input, output) = core::schema::remote_ssh();
        CapabilitySchema { input, output }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        // Same `{vps_id, workspace?}` shape as dev.open.
        let parsed = core::open_input(&input).map_err(cerr)?;

        let written = cap(ctx, "vps.profile.write", json!({ "vps_id": parsed.vps_id })).await?;
        let alias = written["host"]
            .as_str()
            .ok_or_else(|| internal("vps.profile.write reply missing host"))?;

        // As with dev.open: explicit input first, the install row's
        // stored workspace otherwise. The row is optional here —
        // Remote-SSH works on a box that never ran dev.setup. The
        // stored value is re-validated before it reaches the deep
        // link, which embeds it verbatim rather than encoding it.
        let workspace = match parsed.workspace {
            Some(w) => Some(w),
            None => {
                let out = cap(ctx, "inventory.dev.get", json!({ "vps_id": parsed.vps_id })).await?;
                core::row_workspace(&out["install"])
            }
        };

        Ok(json!({
            "alias": alias,
            "url": core::remote_ssh_url(alias, workspace.as_deref()),
        }))
    }
}

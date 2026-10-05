//! M4 Task 5 acceptance: `dev.status` / `dev.open` / `dev.close` /
//! `dev.remote_ssh` — the non-job reachability caps. `ssh.exec`,
//! `ssh.forward`, `ssh.forward_stop`, and `vps.profile.write` are
//! scripted fakes (no SSH, no tunnel, no file writes ever run);
//! `inventory.vps.get` and `inventory.dev.*` are the real platform caps
//! over a temp-db `Inventory`.
//!
//! Covered: open without an install row → `invalid_input`; open on a
//! `failed` row → `invalid_input`; a live open reports the forward's
//! local_port in a `127.0.0.1` URL; a workspace lands percent-encoded
//! as `?folder=` and falls back to the row's stored workspace;
//! `remote_ssh` issues the `vps.profile.write` call and the `vscode://`
//! deep link; `close` maps to `ssh.forward_stop` on the dev port;
//! `status` reports the row + probe + forward and degrades probe or
//! forward failures to `false`/`null` rather than erroring.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use remotease_inventory::{Inventory, NewVps};
use remotease_jobs::Jobs;
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, Registry,
};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

/// Scripted `ssh.exec`: records every command and replies from a
/// per-test queue, in call order. An unscripted call errors.
struct FakeExec {
    calls: Mutex<Vec<String>>,
    replies: Mutex<VecDeque<Value>>,
}

impl FakeExec {
    fn new(replies: Vec<Value>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.into()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Capability for FakeExec {
    fn name(&self) -> &'static str {
        "ssh.exec"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!({"type": "object"}),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        let cmd = input["cmd"].as_str().unwrap_or_default().to_string();
        self.calls.lock().unwrap().push(cmd.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| CapabilityError::Internal(format!("unscripted ssh.exec: {cmd}")))
    }
}

/// Records the exact input of each call and replies with a fixed
/// result — stands in for `ssh.forward`, `ssh.forward_stop`, and
/// `vps.profile.write`.
struct FakeCap {
    cap_name: &'static str,
    calls: Mutex<Vec<Value>>,
    reply: Result<Value, CapabilityError>,
}

impl FakeCap {
    fn new(cap_name: &'static str, reply: Value) -> Self {
        Self {
            cap_name,
            calls: Mutex::new(Vec::new()),
            reply: Ok(reply),
        }
    }

    fn failing(cap_name: &'static str, err: CapabilityError) -> Self {
        Self {
            cap_name,
            calls: Mutex::new(Vec::new()),
            reply: Err(err),
        }
    }

    fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Capability for FakeCap {
    fn name(&self) -> &'static str {
        self.cap_name
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!({"type": "object"}),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        self.calls.lock().unwrap().push(input);
        match &self.reply {
            Ok(v) => Ok(v.clone()),
            Err(e) => Err(match e {
                CapabilityError::InvalidInput(m) => CapabilityError::InvalidInput(m.clone()),
                CapabilityError::NotFound(m) => CapabilityError::NotFound(m.clone()),
                CapabilityError::PermissionDenied(m) => {
                    CapabilityError::PermissionDenied(m.clone())
                }
                CapabilityError::Internal(m) => CapabilityError::Internal(m.clone()),
                CapabilityError::RateLimited { retry_after_ms } => CapabilityError::RateLimited {
                    retry_after_ms: *retry_after_ms,
                },
            }),
        }
    }
}

struct Harness {
    #[allow(dead_code)]
    dir: TempDir,
    registry: Registry,
    exec: Arc<FakeExec>,
    forward: Arc<FakeCap>,
    forward_status: Arc<FakeCap>,
    forward_stop: Arc<FakeCap>,
    profile_write: Arc<FakeCap>,
    vps_id: i64,
}

/// `exec_replies` scripts `ssh.exec` in call order; `forward` /
/// `forward_status` / `forward_stop` / `profile_write` answer every call
/// with their fixed replies (or the injected error).
async fn harness(
    exec_replies: Vec<Value>,
    forward_reply: Result<Value, CapabilityError>,
    forward_status_reply: Result<Value, CapabilityError>,
    forward_stop_reply: Value,
    profile_reply: Value,
) -> Harness {
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = Arc::new(
        SecretStore::open(
            &dir.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let jobs = Jobs::new(
        inventory.clone(),
        secrets.clone(),
        dir.path().join("job-logs"),
    );
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());

    let vps_id = inventory
        .add_vps(NewVps {
            name: "dev-box".to_string(),
            provider: None,
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            ssh_port: 22,
            ssh_user: "root".to_string(),
            key_ref: None,
            password_ref: None,
            external_id: None,
        })
        .await
        .unwrap()
        .id;

    let exec = Arc::new(FakeExec::new(exec_replies));
    registry.register(exec.clone());
    let forward = Arc::new(match forward_reply {
        Ok(v) => FakeCap::new("ssh.forward", v),
        Err(e) => FakeCap::failing("ssh.forward", e),
    });
    registry.register(forward.clone());
    let forward_status = Arc::new(match forward_status_reply {
        Ok(v) => FakeCap::new("ssh.forward_status", v),
        Err(e) => FakeCap::failing("ssh.forward_status", e),
    });
    registry.register(forward_status.clone());
    let forward_stop = Arc::new(FakeCap::new("ssh.forward_stop", forward_stop_reply));
    registry.register(forward_stop.clone());
    let profile_write = Arc::new(FakeCap::new("vps.profile.write", profile_reply));
    registry.register(profile_write.clone());
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::DevGetCapability));
    registry.register(Arc::new(remotease_platform_caps::DevSetCapability));
    registry.register(Arc::new(remotease_platform_caps::DevRemoveCapability));
    registry.register(Arc::new(remotease_platform_caps::DevListCapability));
    remotease_app_dev::register(&registry);

    Harness {
        dir,
        registry,
        exec,
        forward,
        forward_status,
        forward_stop,
        profile_write,
        vps_id,
    }
}

/// The standard rig: a working forward on 42000 (and a live one for
/// `ssh.forward_status` to report), a stop that reports 1, and a
/// profile write answering the derived host alias.
async fn rig(exec_replies: Vec<Value>) -> Harness {
    harness(
        exec_replies,
        Ok(json!({
            "local_port": 42000,
            "url": "http://127.0.0.1:42000",
        })),
        Ok(json!({
            "forward": {
                "local_port": 42000,
                "url": "http://127.0.0.1:42000",
            }
        })),
        json!({ "stopped": 1 }),
        json!({
            "vps_id": 0,
            "host": "remotease-dev-box",
            "path": "/home/u/.ssh/config.d/remotease-dev-box",
            "key_path": "/home/u/.remotease/keys/remotease-dev-box",
        }),
    )
    .await
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

/// Seed an `inventory.dev` row through the real cap.
async fn seed_row(h: &Harness, status: &str, workspace: Option<&str>) {
    invoke(
        h,
        "inventory.dev.set",
        json!({
            "install": {
                "vps_id": h.vps_id,
                "flavor": "code-server",
                "version": "4.138.0",
                "remote_port": 8080,
                "workspace": workspace,
                "status": status,
                "installed_at": "1700000000",
            }
        }),
    )
    .await
    .unwrap();
}

// ── dev.open ────────────────────────────────────────────────────────

#[tokio::test]
async fn open_without_install_is_invalid_input() {
    let h = rig(Vec::new()).await;
    let err = invoke(&h, "dev.open", json!({ "vps_id": h.vps_id }))
        .await
        .expect_err("open without an install row must fail");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
    assert!(
        err.to_string().contains("dev.setup"),
        "the error must point at dev.setup: {err}"
    );
    assert!(
        h.forward.calls().is_empty(),
        "no forward may open for a box that was never installed"
    );
}

#[tokio::test]
async fn open_with_failed_install_is_invalid_input() {
    let h = rig(Vec::new()).await;
    seed_row(&h, "failed", None).await;
    let err = invoke(&h, "dev.open", json!({ "vps_id": h.vps_id }))
        .await
        .expect_err("a failed install is not openable");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
    assert!(h.forward.calls().is_empty());
}

#[tokio::test]
async fn open_returns_the_forward_url_and_local_port() {
    let h = rig(Vec::new()).await;
    seed_row(&h, "installed", None).await;
    let out = invoke(&h, "dev.open", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["local_port"], json!(42000));
    assert_eq!(out["url"], json!("http://127.0.0.1:42000/"));

    // The forward request targets the dev app's code-server port.
    let calls = h.forward.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["vps_id"], json!(h.vps_id));
    assert_eq!(calls[0]["remote_port"], json!(8080));
}

#[tokio::test]
async fn open_workspace_lands_url_encoded_as_folder() {
    let h = rig(Vec::new()).await;
    seed_row(&h, "installed", None).await;
    let out = invoke(
        &h,
        "dev.open",
        json!({ "vps_id": h.vps_id, "workspace": "/srv/app" }),
    )
    .await
    .unwrap();
    assert_eq!(
        out["url"],
        json!("http://127.0.0.1:42000/?folder=%2Fsrv%2Fapp"),
        "the workspace must reach ?folder= percent-encoded"
    );
}

#[tokio::test]
async fn open_falls_back_to_the_install_rows_workspace() {
    let h = rig(Vec::new()).await;
    seed_row(&h, "installed", Some("/data/proj")).await;
    let out = invoke(&h, "dev.open", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(
        out["url"],
        json!("http://127.0.0.1:42000/?folder=%2Fdata%2Fproj")
    );

    // An explicit input workspace overrides the stored one.
    let out = invoke(
        &h,
        "dev.open",
        json!({ "vps_id": h.vps_id, "workspace": "/other" }),
    )
    .await
    .unwrap();
    assert_eq!(out["url"], json!("http://127.0.0.1:42000/?folder=%2Fother"));
}

#[tokio::test]
async fn open_drops_an_unsafe_stored_workspace() {
    // `inventory.dev.set` is a record store — it applies no charset
    // check — so a row can carry text `dev.setup` itself would never
    // have written. The fallback must re-validate before the value
    // reaches a URL: an unsafe stored workspace is dropped, not
    // encoded or embedded.
    let h = rig(Vec::new()).await;
    for bad in ["/bad path?x=1#f", "/a/../b", "w;rm -rf /"] {
        seed_row(&h, "installed", Some(bad)).await;
        let out = invoke(&h, "dev.open", json!({ "vps_id": h.vps_id }))
            .await
            .unwrap();
        assert_eq!(
            out["url"],
            json!("http://127.0.0.1:42000/"),
            "stored workspace {bad:?} must be dropped"
        );
    }
}

#[tokio::test]
async fn open_rejects_unsafe_workspace_before_any_forward() {
    let h = rig(Vec::new()).await;
    seed_row(&h, "installed", None).await;
    let err = invoke(
        &h,
        "dev.open",
        json!({ "vps_id": h.vps_id, "workspace": "/srv/x;touch /tmp/pwn" }),
    )
    .await
    .expect_err("shell metacharacters in workspace must be rejected");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
    assert!(h.forward.calls().is_empty());
}

// ── dev.remote_ssh ──────────────────────────────────────────────────

#[tokio::test]
async fn remote_ssh_writes_profile_and_returns_deep_link() {
    let h = rig(Vec::new()).await;
    let out = invoke(&h, "dev.remote_ssh", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["alias"], json!("remotease-dev-box"));
    assert_eq!(
        out["url"],
        json!("vscode://vscode-remote/ssh-remote+remotease-dev-box")
    );

    let calls = h.profile_write.calls();
    assert_eq!(calls.len(), 1, "profile write is the alias source");
    assert_eq!(calls[0]["vps_id"], json!(h.vps_id));
}

#[tokio::test]
async fn remote_ssh_appends_workspace_to_the_deep_link() {
    let h = rig(Vec::new()).await;
    let out = invoke(
        &h,
        "dev.remote_ssh",
        json!({ "vps_id": h.vps_id, "workspace": "/srv/app" }),
    )
    .await
    .unwrap();
    assert_eq!(
        out["url"],
        json!("vscode://vscode-remote/ssh-remote+remotease-dev-box/srv/app")
    );
}

#[tokio::test]
async fn remote_ssh_falls_back_to_the_install_rows_workspace() {
    let h = rig(Vec::new()).await;
    seed_row(&h, "installed", Some("/data/proj")).await;
    let out = invoke(&h, "dev.remote_ssh", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(
        out["url"],
        json!("vscode://vscode-remote/ssh-remote+remotease-dev-box/data/proj")
    );
}

#[tokio::test]
async fn remote_ssh_drops_an_unsafe_stored_workspace() {
    // Same unvalidated-row hazard as dev.open, but worse: the deep link
    // embeds the workspace verbatim, so `?`, `#`, spaces, or `..` would
    // land raw in `vscode://vscode-remote/ssh-remote+<alias>/<ws>`.
    // Re-validated before use — an unsafe stored value drops the
    // workspace suffix entirely.
    let h = rig(Vec::new()).await;
    for bad in ["/bad path?x=1#f", "/a/../b", "w;rm -rf /", "x y"] {
        seed_row(&h, "installed", Some(bad)).await;
        let out = invoke(&h, "dev.remote_ssh", json!({ "vps_id": h.vps_id }))
            .await
            .unwrap();
        assert_eq!(
            out["url"],
            json!("vscode://vscode-remote/ssh-remote+remotease-dev-box"),
            "stored workspace {bad:?} must not reach the deep link"
        );
    }
}

// ── dev.close ───────────────────────────────────────────────────────

#[tokio::test]
async fn close_maps_to_forward_stop_on_the_dev_port() {
    let h = rig(Vec::new()).await;
    let out = invoke(&h, "dev.close", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["stopped"], json!(1));

    let calls = h.forward_stop.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["vps_id"], json!(h.vps_id));
    assert_eq!(calls[0]["remote_port"], json!(8080));
}

#[tokio::test]
async fn close_when_nothing_is_forwarded_reports_zero() {
    let h = harness(
        Vec::new(),
        Ok(json!({ "local_port": 42000, "url": "http://127.0.0.1:42000" })),
        Ok(json!({ "forward": null })),
        json!({ "stopped": 0 }),
        json!({ "vps_id": 0, "host": "remotease-dev-box", "path": "p", "key_path": null }),
    )
    .await;
    let out = invoke(&h, "dev.close", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["stopped"], json!(0), "stopping is idempotent");
}

// ── dev.status ──────────────────────────────────────────────────────

#[tokio::test]
async fn status_reports_row_probe_and_forward() {
    // pgrep reports a pid; the trailing healthz curl exits 0.
    let h = rig(vec![
        json!({ "exit_code": 0, "stdout": "4242\n", "stderr": "" }),
    ])
    .await;
    seed_row(&h, "installed", Some("/srv/app")).await;

    let out = invoke(&h, "dev.status", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["install"]["status"], json!("installed"));
    assert_eq!(out["install"]["version"], json!("4.138.0"));
    assert_eq!(out["running"], json!(true));
    assert_eq!(out["listening"], json!(true));
    assert_eq!(out["forward"]["local_port"], json!(42000));
    assert_eq!(out["forward"]["url"], json!("http://127.0.0.1:42000"));

    // The probe runs the generated verify command against the box.
    let calls = h.exec.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains("pgrep"), "probe must check the process");
    // The forward lookup asks the zero-side-effect read for the dev
    // port — `ssh.forward` (which would materialize the keyfile and
    // spawn a tunnel) is never invoked by a status call.
    assert_eq!(h.forward_status.calls()[0]["remote_port"], json!(8080));
    assert!(
        h.forward.calls().is_empty(),
        "dev.status must not open or rewrite a forward"
    );
}

#[tokio::test]
async fn status_probe_failure_is_running_false_not_an_error() {
    // Unscripted ssh.exec → the cap errors; a dead box is a status
    // verdict, not a status failure.
    let h = rig(Vec::new()).await;
    seed_row(&h, "installed", None).await;
    let out = invoke(&h, "dev.status", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["install"]["status"], json!("installed"));
    assert_eq!(out["running"], json!(false));
    assert_eq!(out["listening"], json!(false));
}

#[tokio::test]
async fn status_probe_nonzero_exit_is_not_listening() {
    // pgrep found nothing (empty stdout) and healthz failed (exit ≠ 0).
    let h = rig(vec![json!({
        "exit_code": 7,
        "stdout": "",
        "stderr": "curl: (7) connection refused",
    })])
    .await;
    seed_row(&h, "installed", None).await;
    let out = invoke(&h, "dev.status", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["running"], json!(false));
    assert_eq!(out["listening"], json!(false));
}

#[tokio::test]
async fn status_forward_failure_degrades_to_null() {
    // e.g. a platform-side forward read failure — status still reports
    // the row and probe.
    let h = harness(
        vec![json!({ "exit_code": 0, "stdout": "4242\n", "stderr": "" })],
        Ok(json!({ "local_port": 42000, "url": "http://127.0.0.1:42000" })),
        Err(CapabilityError::Internal("forward read broke".to_string())),
        json!({ "stopped": 0 }),
        json!({ "vps_id": 0, "host": "remotease-dev-box", "path": "p", "key_path": null }),
    )
    .await;
    seed_row(&h, "installed", None).await;
    let out = invoke(&h, "dev.status", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["running"], json!(true));
    assert_eq!(out["forward"], json!(null));
}

#[tokio::test]
async fn status_without_install_row_reports_empty_state() {
    let h = rig(Vec::new()).await;
    let out = invoke(&h, "dev.status", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["install"], json!(null));
    assert_eq!(out["running"], json!(false));
    assert_eq!(out["listening"], json!(false));
    assert_eq!(out["forward"], json!(null));
    // Nothing was ever installed: no ssh exec and no forward lookup are
    // attempted against the box.
    assert!(h.exec.calls().is_empty(), "no probe for a null row");
    assert!(h.forward.calls().is_empty(), "no forward for a null row");
    assert!(
        h.forward_status.calls().is_empty(),
        "no forward lookup for a null row"
    );
}

// ── flags ───────────────────────────────────────────────────────────

#[tokio::test]
async fn status_open_close_remote_ssh_are_plain_caps() {
    let h = rig(Vec::new()).await;
    let metas = h.registry.list(&Actor::Human);
    for name in ["dev.status", "dev.open", "dev.close", "dev.remote_ssh"] {
        let meta = metas
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("{name} is registered"));
        assert!(
            !meta.flags.destructive && !meta.flags.long_running && !meta.flags.human_only,
            "{name} is a read/open action outside any job — no gating flags"
        );
    }
}

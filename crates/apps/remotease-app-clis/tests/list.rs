//! M5 Task 6 acceptance (list): `clis.list` — the live fleet probe
//! driven through the registry. `ssh.exec`/`ssh.probe` are scripted
//! fakes (no SSH ever runs — the probe output is a canned reply);
//! `inventory.vps.get` and `inventory.clis.*` are the real platform
//! caps over a temp-db `Inventory`.
//!
//! Covered: unknown vps → `not_found` before any exec; unreachable box
//! → `invalid_input` and no persisted row; the composite probe parses
//! installed/absent/versionless tools and persists the `clis` scope
//! row; a probe transport failure surfaces as `internal`.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use remotease_inventory::{Inventory, NewVps};
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, NoopJobs,
    Registry,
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

/// Scripted `ssh.probe`: always answers with the same reachability.
struct FakeProbe {
    reachable: bool,
}

#[async_trait]
impl Capability for FakeProbe {
    fn name(&self) -> &'static str {
        "ssh.probe"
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

    async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
        Ok(json!({ "reachable": self.reachable }))
    }
}

struct Harness {
    registry: Registry,
    exec: Arc<FakeExec>,
    vps_id: i64,
    _dir: TempDir,
}

/// `exec_replies` scripts `ssh.exec` in call order; `reachable` is the
/// `ssh.probe` verdict.
async fn harness(exec_replies: Vec<Value>, reachable: bool) -> Harness {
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
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(NoopJobs));

    let vps_id = inventory
        .add_vps(NewVps {
            name: "fleet-box".to_string(),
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

    let exec = Arc::new(FakeExec {
        calls: Mutex::new(Vec::new()),
        replies: Mutex::new(exec_replies.into()),
    });
    registry.register(exec.clone());
    registry.register(Arc::new(FakeProbe { reachable }));
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisGetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisSetCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisMergeToolCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisRemoveCapability));
    registry.register(Arc::new(remotease_platform_caps::ClisListCapability));
    remotease_app_clis::register(&registry);

    Harness {
        registry,
        exec,
        vps_id,
        _dir: dir,
    }
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

/// `{exit_code, stdout, stderr}` shaped like a real `ssh.exec` reply.
fn exec_ok(stdout: &str) -> Value {
    json!({ "exit_code": 0, "stdout": stdout, "stderr": "" })
}

/// Decode the base64 payload out of the transported `echo '<b64>' |`
/// script command — the test's view of what the remote `bash` receives.
fn decode_script(cmd: &str) -> String {
    use base64::Engine;
    let payload = cmd
        .strip_prefix("echo '")
        .and_then(|s| s.strip_suffix("' | base64 -d | bash -s"))
        .unwrap_or_else(|| panic!("command is not the base64 transport: {cmd}"));
    String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .expect("valid base64"),
    )
    .expect("script is utf-8")
}

#[tokio::test]
async fn unknown_vps_is_not_found_before_any_exec() {
    let h = harness(Vec::new(), true).await;
    let err = invoke(&h, "clis.list", json!({ "vps_id": 4242 }))
        .await
        .expect_err("unknown vps must fail");
    assert_eq!(err.code(), "not_found", "got: {err}");
    assert!(
        h.exec.calls.lock().unwrap().is_empty(),
        "no ssh.exec may run for an unknown box"
    );
}

#[tokio::test]
async fn unreachable_box_is_invalid_input_and_writes_no_row() {
    let h = harness(Vec::new(), false).await;
    let err = invoke(&h, "clis.list", json!({ "vps_id": h.vps_id }))
        .await
        .expect_err("unreachable box must fail");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
    assert!(err.to_string().contains("unreachable"), "got: {err}");

    // No exec ran and no state row was persisted — an unreachable box
    // must not overwrite the last honest probe.
    assert!(h.exec.calls.lock().unwrap().is_empty());
    let out = invoke(&h, "inventory.clis.get", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["record"], Value::Null);
}

#[tokio::test]
async fn list_probes_every_tool_and_persists_the_row() {
    // claude installed with a version, codex absent, gemini installed
    // but unversioned, aider's line missing entirely.
    let probe_out = "claude-code\t2.1.5 (Claude Code)\ncodex\t\ngemini-cli\t-\n";
    let h = harness(vec![exec_ok(probe_out)], true).await;

    let out = invoke(&h, "clis.list", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();

    // Exactly one exec — the composite probe script, base64'd, covering
    // the whole catalog.
    let calls = h.exec.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "exec calls: {calls:?}");
    let script = decode_script(&calls[0]);
    for t in remotease_app_clis::core::CATALOG {
        assert!(script.contains(t.probe_cmd), "{} probe missing", t.name);
    }

    let tools = out["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4, "the reply covers the whole catalog");
    let find = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
    assert_eq!(find("claude-code")["installed"], json!(true));
    assert_eq!(find("claude-code")["version"], json!("2.1.5 (Claude Code)"));
    assert_eq!(find("codex")["installed"], json!(false));
    assert_eq!(find("codex")["version"], Value::Null);
    assert_eq!(find("gemini-cli")["installed"], json!(true));
    assert_eq!(find("gemini-cli")["version"], Value::Null);
    assert_eq!(find("aider")["installed"], json!(false));

    // The persisted row carries the installed tools only.
    let out = invoke(&h, "inventory.clis.get", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    let stored = out["record"]["tools"].as_array().unwrap();
    assert_eq!(stored.len(), 2, "stored row: {}", out["record"]);
    assert_eq!(stored[0]["name"], json!("claude-code"));
    assert_eq!(stored[1]["name"], json!("gemini-cli"));
    assert!(out["record"]["probed_at"].as_str().is_some());
}

#[tokio::test]
async fn probe_transport_failure_is_internal_not_a_lie() {
    // An exec that fails outright (host-key mismatch, dead transport)
    // must surface as an error — writing an empty row would report a
    // false "nothing installed".
    let h = harness(
        vec![json!({ "exit_code": 255, "stdout": "", "stderr": "ssh: connect to host: Connection refused" })],
        true,
    )
    .await;
    let err = invoke(&h, "clis.list", json!({ "vps_id": h.vps_id }))
        .await
        .expect_err("a dead probe must fail");
    assert_eq!(err.code(), "internal", "got: {err}");

    let out = invoke(&h, "inventory.clis.get", json!({ "vps_id": h.vps_id }))
        .await
        .unwrap();
    assert_eq!(out["record"], Value::Null);
}

#[tokio::test]
async fn clis_list_has_default_flags() {
    let h = harness(Vec::new(), true).await;
    let meta = h
        .registry
        .list(&Actor::Human)
        .into_iter()
        .find(|m| m.name == "clis.list")
        .expect("clis.list is registered");
    assert!(
        !meta.flags.destructive && !meta.flags.long_running && !meta.flags.human_only,
        "a read-only probe carries no flags"
    );
}

//! Opt-in local telemetry (M8 T6): a JSONL event sink carrying only
//! capability names + outcome codes, gated by `telemetry.enabled`
//! (default false — `REMOTEASE_TELEMETRY` overrides per-process).
//!
//! - Disabled means no `telemetry/` dir is even created and `emit` is a
//!   no-op.
//! - Enabled writes `{ts, kind, ...fields}` lines to
//!   `<data-dir>/telemetry/events.jsonl`.
//! - A job reaching a terminal state emits exactly one `job_finished`
//!   event; a failed capability call emits one `capability_error` at the
//!   registry boundary.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use remotease_core::config::Config;
use remotease_core::telemetry::TelemetrySink;
use remotease_inventory::Inventory;
use remotease_jobs::{JobState, Jobs};
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, JobHandler,
    JobMeta, JobRun, Registry,
};
use remotease_secrets::{SecretStore, SecretString};
use serde_json::{Value, json};

// Guards every test that mutates OR READS REMOTEASE_TELEMETRY —
// Config::load reads it, so each Config::load caller holds the lock to
// keep env mutation from racing a reader.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn events_path(dir: &Path) -> PathBuf {
    dir.join("telemetry").join("events.jsonl")
}

fn read_events(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(events_path(dir))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is one JSON object"))
        .collect()
}

/// The inventory/secrets/jobs/registry set every platform test opens the
/// same way (mirrors `open_platform`).
async fn platform(dir: &Path) -> (Jobs, Registry) {
    let inventory = Inventory::open(&dir.join("remotease.db")).await.unwrap();
    let secrets = Arc::new(
        SecretStore::open(&dir.join("secrets"), &SecretString::from("pw".to_owned())).unwrap(),
    );
    let jobs = Jobs::new(inventory.clone(), secrets.clone(), dir.join("job-logs"));
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    (jobs, registry)
}

#[tokio::test]
async fn disabled_sink_creates_nothing_and_emits_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let sink = TelemetrySink::new(dir.path(), false);

    sink.emit(
        "job_finished",
        json!({"capability": "test.cap", "state": "done"}),
    )
    .await;

    assert!(
        !dir.path().join("telemetry").exists(),
        "disabled telemetry must not even create the dir"
    );
    assert!(!sink.enabled());
}

#[tokio::test]
async fn enabled_sink_appends_jsonl_with_allowed_keys_only() {
    let dir = tempfile::tempdir().unwrap();
    let sink = TelemetrySink::new(dir.path(), true);
    assert!(sink.enabled());

    sink.emit(
        "job_finished",
        json!({"capability": "test.cap", "state": "done"}),
    )
    .await;
    sink.emit(
        "capability_error",
        json!({"capability": "test.fail", "code": "permission_denied"}),
    )
    .await;

    let events = read_events(dir.path());
    assert_eq!(events.len(), 2, "{events:?}");
    let allowed = ["ts", "kind", "capability", "state", "code"];
    for (event, kind) in events.iter().zip(["job_finished", "capability_error"]) {
        let obj = event.as_object().unwrap();
        assert_eq!(obj["kind"], json!(kind));
        assert!(obj["ts"].is_i64(), "ts is a unix timestamp: {obj:?}");
        for key in obj.keys() {
            assert!(
                allowed.contains(&key.as_str()),
                "unexpected key {key} in {obj:?}"
            );
        }
    }
    assert_eq!(events[0]["capability"], json!("test.cap"));
    assert_eq!(events[0]["state"], json!("done"));
    assert_eq!(events[1]["code"], json!("permission_denied"));
}

#[tokio::test]
async fn stamped_ts_and_kind_win_over_caller_supplied_fields() {
    let dir = tempfile::tempdir().unwrap();
    let sink = TelemetrySink::new(dir.path(), true);

    // `ts`/`kind` are envelope keys the sink stamps itself — a field by
    // either name must never overwrite them.
    sink.emit(
        "job_finished",
        json!({"ts": 1, "kind": "spoofed", "capability": "test.cap"}),
    )
    .await;

    let events = read_events(dir.path());
    assert_eq!(events.len(), 1, "{events:?}");
    let obj = events[0].as_object().unwrap();
    assert_eq!(obj["kind"], json!("job_finished"));
    assert!(obj["ts"].as_i64().unwrap() > 1, "real timestamp: {obj:?}");
    assert_eq!(obj["capability"], json!("test.cap"));
}

#[tokio::test]
async fn job_reaching_terminal_state_emits_exactly_one_event() {
    let dir = tempfile::tempdir().unwrap();
    let (jobs, _registry) = platform(dir.path()).await;
    jobs.attach_telemetry(Arc::new(TelemetrySink::new(dir.path(), true)));

    struct OkJob;
    #[async_trait]
    impl JobHandler for OkJob {
        async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
            job.log("working").await?;
            Ok(json!({"done": true}))
        }
    }

    let id = jobs
        .submit(
            Arc::new(OkJob),
            JobMeta {
                capability: "test.cap".to_string(),
                input_hash: "deadbeef".to_string(),
                actor: Actor::Human,
                requires_approval: false,
            },
        )
        .await
        .unwrap();

    // Wait for the runner to reach a terminal state.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let rec = jobs.get(id).await.unwrap();
        if matches!(
            rec.state,
            JobState::Done | JobState::Failed { .. } | JobState::Interrupted
        ) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "job {id:?} never reached a terminal state"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // The runner flips the job to a terminal state first and emits the
    // telemetry event just after, so the event can trail `jobs.get` under
    // load. Wait for it, then give a duplicate emission a moment to show
    // up before asserting "exactly one".
    let event_deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !read_events(dir.path())
        .iter()
        .any(|e| e["kind"] == json!("job_finished"))
    {
        assert!(
            std::time::Instant::now() < event_deadline,
            "job_finished never arrived: {:?}",
            read_events(dir.path())
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;

    let events = read_events(dir.path());
    let finished: Vec<&Value> = events
        .iter()
        .filter(|e| e["kind"] == json!("job_finished"))
        .collect();
    assert_eq!(finished.len(), 1, "exactly one job_finished: {events:?}");
    assert_eq!(finished[0]["capability"], json!("test.cap"));
    assert_eq!(finished[0]["state"], json!("done"));
}

#[tokio::test]
async fn failed_capability_call_emits_one_capability_error() {
    let dir = tempfile::tempdir().unwrap();
    let (jobs, registry) = platform(dir.path()).await;
    let registry = registry.with_telemetry(Some(Arc::new(TelemetrySink::new(dir.path(), true))));
    jobs.attach_registry(registry.clone());

    struct FailCap;
    #[async_trait]
    impl Capability for FailCap {
        fn name(&self) -> &'static str {
            "test.fail"
        }
        fn schema(&self) -> CapabilitySchema {
            CapabilitySchema {
                input: json!({"type": "object"}),
                output: json!({}),
            }
        }
        fn flags(&self) -> CapabilityFlags {
            CapabilityFlags::default()
        }
        async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
            Err(CapabilityError::PermissionDenied("nope".to_string()))
        }
    }

    struct OkCap;
    #[async_trait]
    impl Capability for OkCap {
        fn name(&self) -> &'static str {
            "test.ok"
        }
        fn schema(&self) -> CapabilitySchema {
            CapabilitySchema {
                input: json!({"type": "object"}),
                output: json!({}),
            }
        }
        fn flags(&self) -> CapabilityFlags {
            CapabilityFlags::default()
        }
        async fn call(&self, _ctx: &CallCtx, _input: Value) -> Result<Value, CapabilityError> {
            Ok(json!({"ok": true}))
        }
    }

    registry.register(Arc::new(FailCap));
    registry.register(Arc::new(OkCap));

    registry
        .invoke(Actor::Human, "test.ok", json!({}))
        .await
        .unwrap();
    registry
        .invoke(Actor::Human, "test.fail", json!({}))
        .await
        .unwrap_err();

    let events = read_events(dir.path());
    let errors: Vec<&Value> = events
        .iter()
        .filter(|e| e["kind"] == json!("capability_error"))
        .collect();
    assert_eq!(errors.len(), 1, "one error, one event: {events:?}");
    assert_eq!(errors[0]["capability"], json!("test.fail"));
    assert_eq!(errors[0]["code"], json!("permission_denied"));
    // A successful call emits nothing.
    assert!(
        events.iter().all(|e| e["capability"] != json!("test.ok")),
        "successful calls produce no events: {events:?}"
    );
}

#[tokio::test]
async fn unregistered_capability_error_omits_caller_controlled_name() {
    let dir = tempfile::tempdir().unwrap();
    let (_jobs, registry) = platform(dir.path()).await;
    let registry = registry.with_telemetry(Some(Arc::new(TelemetrySink::new(dir.path(), true))));

    // Until the lookup succeeds `name` is arbitrary caller text — an
    // attacker could inject IPs/hostnames into events.jsonl. A
    // `not_found` event must carry the code only.
    registry
        .invoke(Actor::Human, "203.0.113.7.evil.example.com", json!({}))
        .await
        .unwrap_err();

    let events = read_events(dir.path());
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], json!("capability_error"));
    assert_eq!(events[0]["code"], json!("not_found"));
    assert!(
        !events[0].as_object().unwrap().contains_key("capability"),
        "unregistered names are caller input, not telemetry: {events:?}"
    );
}

#[test]
fn telemetry_disabled_by_default() {
    let _guard = ENV_LOCK.lock().unwrap();
    // SAFETY: ENV_LOCK serializes every reader/writer of this var in the
    // test binary; removed again before the guard drops.
    unsafe {
        std::env::remove_var("REMOTEASE_TELEMETRY");
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");

    let cfg = Config::load(Some(&path), None).unwrap();
    assert!(
        !cfg.telemetry_enabled,
        "telemetry is opt-in, not default-on"
    );
}

#[test]
fn telemetry_enabled_from_file() {
    let _guard = ENV_LOCK.lock().unwrap();
    unsafe {
        std::env::remove_var("REMOTEASE_TELEMETRY");
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");
    std::fs::write(&path, r#"{"telemetry": {"enabled": true}}"#).unwrap();

    let cfg = Config::load(Some(&path), None).unwrap();
    assert!(cfg.telemetry_enabled);
}

#[test]
fn telemetry_env_overrides_file() {
    let _guard = ENV_LOCK.lock().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.json");
    std::fs::write(&path, r#"{"telemetry": {"enabled": false}}"#).unwrap();
    // SAFETY: ENV_LOCK serializes every reader/writer of this var in the
    // test binary; removed again before the guard drops.
    unsafe {
        std::env::set_var("REMOTEASE_TELEMETRY", "1");
    }

    let cfg = Config::load(Some(&path), None).unwrap();

    unsafe {
        std::env::remove_var("REMOTEASE_TELEMETRY");
    }
    assert!(
        cfg.telemetry_enabled,
        "REMOTEASE_TELEMETRY=1 should override the file value"
    );
}

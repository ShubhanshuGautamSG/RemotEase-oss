//! M3 Task 9 acceptance (wasm twin): the `marketplace` app running as a
//! wasm32-wasip1 plugin must produce identical external behavior to the
//! in-tree registration — same capability names, same schemas and flags,
//! same filtered catalog, same approval-gated provision job.
//!
//! `src/bin/market_plugin.rs` is compiled for `wasm32-wasip1` on demand
//! via `cargo build --target wasm32-wasip1`. If the target or bin is
//! absent the tests skip gracefully (eprintln + early return) — the
//! environment blueprint provides the target, so a skip on a provisioned
//! machine is a red flag.
//!
//! Every `cap_call` the guest makes lands on MockAdapter-backed
//! `provider.*` caps: no provider HTTP ever runs — the only network on
//! this path is the best-effort `ssh.probe` against the loopback ip the
//! mock reports, which fails fast and is tolerated as `unreachable`.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use remotease_inventory::Inventory;
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_plugins::{PlatformServices, PluginCapability, PluginHost};
use remotease_providers::mock::MockAdapter;
use remotease_providers::{
    AdapterRegistry, CreatedServer, ProviderAdapter, ProviderPlan, ServerStatus,
};
use remotease_registry::{Actor, CapabilityError, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const TOKEN: &str = "wasm-market-provider-token-zzz999";

/// Build `market_plugin` for wasm32-wasip1 and return its .wasm path.
/// `None` (with an eprintln) only when the wasm32-wasip1 target itself is
/// not installed — any other build failure (missing bin, compile error)
/// fails the test: this environment provides the target.
fn build_plugin() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let target_dir = manifest_dir.join("target-wasm");
    let artifact = target_dir
        .join("wasm32-wasip1")
        .join("debug")
        .join("market_plugin.wasm");

    let output = Command::new(env!("CARGO"))
        .arg("build")
        .arg("--manifest-path")
        .arg(manifest_dir.join("Cargo.toml"))
        .arg("--target")
        .arg("wasm32-wasip1")
        .arg("--bin")
        .arg("market_plugin")
        .arg("--target-dir")
        .arg(&target_dir)
        .output()
        .expect("spawn cargo build");
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("may not be installed") || stderr.contains("target may not be installed")
        {
            eprintln!("skipping: wasm32-wasip1 target not installed");
            return None;
        }
        panic!("market_plugin wasm build failed:\n{stderr}");
    }
    assert!(artifact.exists(), "wasm artifact missing: {artifact:?}");
    Some(artifact)
}

struct Rig {
    _dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    inventory: Inventory,
    /// The loaded plugin's manifest — asserted on in the decl test.
    manifest: remotease_plugin_abi::PluginManifest,
}

/// The platform the marketplace guest sees: the primitives the provision
/// job calls (`secrets.new_key`, `inventory.vps.*`, `ssh.probe`) plus the
/// `provider.*` caps backed by the scripted mocks — never a real adapter —
/// and the plugin's own `market.*` adapters on the registry, the same
/// spine serve() builds when `REMOTEASE_MARKET_AS_PLUGIN` swaps
/// registration.
async fn rig(mocks: Vec<Arc<MockAdapter>>) -> Option<Rig> {
    let wasm = build_plugin()?;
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

    registry.register(Arc::new(remotease_platform_caps::SecretsNewKeyCapability));
    registry.register(Arc::new(remotease_platform_caps::VpsAddCapability));
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::VpsSetStatusCapability));
    registry.register(Arc::new(remotease_platform_caps::SshProbeCapability));
    let adapters = AdapterRegistry::with_adapters(
        mocks
            .iter()
            .map(|m| m.clone() as Arc<dyn ProviderAdapter>)
            .collect(),
    );
    for cap in remotease_platform_caps::provider_capabilities(Arc::new(adapters)) {
        registry.register(cap);
    }

    let host = Arc::new(PluginHost::new().expect("PluginHost::new"));
    let handle = host.load(&wasm).await.expect("load market plugin");
    let services = Arc::new(PlatformServices::new(
        registry.clone(),
        inventory.clone(),
        handle.manifest.clone(),
        host.clone(),
        Arc::new(jobs.detached()),
    ));
    for cap in PluginCapability::adapters(&handle, &host, &services) {
        registry.register(cap);
    }

    Some(Rig {
        _dir: dir,
        jobs,
        registry,
        inventory,
        manifest: handle.manifest.clone(),
    })
}

async fn invoke(rig: &Rig, name: &str, input: Value) -> Result<Value, CapabilityError> {
    rig.registry.invoke(Actor::Human, name, input).await
}

/// Seal the canned TOKEN for `provider` — the mock's validate response is
/// queued here so linking is one call.
async fn link(rig: &Rig, mock: &MockAdapter, provider: &str) {
    mock.push_check_token(Ok(()));
    invoke(
        rig,
        "provider.link",
        json!({ "provider": provider, "token": TOKEN }),
    )
    .await
    .unwrap();
}

async fn wait_for(jobs: &Jobs, id: JobId, pred: impl Fn(&JobState) -> bool) -> JobState {
    for _ in 0..3000 {
        let rec = jobs.get(id).await.unwrap();
        if pred(&rec.state) {
            return rec.state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job {} did not reach expected state", id.0);
}

fn plan(
    id: &str,
    vcpus: u32,
    ram_gb: f32,
    disk_gb: u32,
    price: f64,
    regions: &[&str],
) -> ProviderPlan {
    ProviderPlan {
        id: id.to_owned(),
        name: format!("plan-{id}"),
        vcpus,
        ram_gb,
        disk_gb,
        price_by_region: std::collections::BTreeMap::new(),
        price_monthly_usd: price,
        regions: regions.iter().map(|r| r.to_string()).collect(),
    }
}

// ── manifest: the guest's declared contract ──────────────────────────

#[tokio::test]
async fn wasm_manifest_declares_the_marketplace_app() {
    let Some(rig) = rig(vec![]).await else {
        return;
    };
    let manifest = &rig.manifest;
    assert_eq!(manifest.id, "marketplace");
    assert_eq!(manifest.abi, 1);

    let names: Vec<&str> = manifest
        .capabilities
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["market.search", "market.provision", "market.destroy"]
    );

    let decl = |name: &str| {
        manifest
            .capabilities
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("{name} not declared"))
    };
    // `market.provision` orders real infrastructure: destructive +
    // long-running, with `create` the approval gate the job handler
    // enforces. `market.search` is a plain read.
    let provision = decl("market.provision");
    assert!(provision.flags.destructive);
    assert!(provision.flags.long_running);
    assert!(!provision.flags.human_only);
    assert_eq!(
        provision.gated_steps.as_deref(),
        Some(["create".to_string()].as_slice())
    );
    // `market.destroy` tears down real infrastructure: same flags,
    // gated at `destroy`.
    let destroy = decl("market.destroy");
    assert!(destroy.flags.destructive);
    assert!(destroy.flags.long_running);
    assert_eq!(
        destroy.gated_steps.as_deref(),
        Some(["destroy".to_string()].as_slice())
    );
    let search = decl("market.search");
    assert!(!search.flags.destructive);
    assert!(!search.flags.long_running);
    assert!(search.gated_steps.is_none());

    // The cap_call allowlist is exactly what the guest calls — the plan's
    // declared set, nothing ambient.
    let mut required = manifest.required_caps.clone();
    required.sort();
    let mut expected = vec![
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
    ];
    expected.sort();
    assert_eq!(required, expected);
}

// ── market.search through the guest ──────────────────────────────────

#[tokio::test]
async fn wasm_market_search_filters_the_cached_catalog() {
    let mock = Arc::new(MockAdapter::new("mock-a").with_curated(vec![
        plan("m-1", 1, 1.0, 25, 4.0, &["r1"]),
        plan("m-2", 2, 4.0, 40, 12.0, &["r1"]),
        plan("m-3", 4, 16.0, 80, 30.0, &["r2"]),
    ]));
    let Some(rig) = rig(vec![mock]).await else {
        return;
    };

    // Unfiltered (but provider-scoped): everything, sorted price asc.
    let out = invoke(&rig, "market.search", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().expect("plans array");
    assert_eq!(plans.len(), 3);
    assert_eq!(plans[0]["id"], json!("m-1"));
    assert_eq!(plans[0]["provider"], json!("mock-a"));

    // Region + spec minimums + price cap compose, sorted cheapest-first.
    let out = invoke(&rig, "market.search", json!({ "region": "r2" }))
        .await
        .unwrap();
    assert_eq!(out["plans"].as_array().unwrap().len(), 1);
    assert_eq!(out["plans"][0]["id"], json!("m-3"));

    let out = invoke(
        &rig,
        "market.search",
        json!({ "provider": "mock-a", "min_vcpu": 2, "max_price_usd": 12.0 }),
    )
    .await
    .unwrap();
    let plans = out["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0]["id"], json!("m-2"));

    // An unknown provider id is an error, not an empty list.
    let err = invoke(&rig, "market.search", json!({ "provider": "nope" }))
        .await
        .expect_err("unknown provider must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");
}

// ── market.provision through the guest ───────────────────────────────

#[tokio::test]
async fn wasm_provision_parks_at_create_then_provisions_end_to_end() {
    let mock = Arc::new(MockAdapter::new("mock-a").with_curated(vec![plan(
        "m-2",
        2,
        4.0,
        40,
        12.0,
        &["r1"],
    )]));
    let Some(rig) = rig(vec![mock.clone()]).await else {
        return;
    };
    link(&rig, &mock, "mock-a").await;

    // The provider order succeeds but the box lands on loopback — the
    // best-effort ssh.probe fails fast and the job still completes.
    mock.push_create(Ok(CreatedServer {
        server_id: "srv-1".to_owned(),
        ip: Some("127.0.0.1".to_owned()),
    }));
    mock.push_status(Ok(ServerStatus::Active {
        ip: "127.0.0.1".to_owned(),
    }));

    // An unknown provider fails at submit time, before any job row exists.
    let err = invoke(
        &rig,
        "market.provision",
        json!({ "provider": "nope", "plan_id": "m-2", "region": "r1", "name": "x" }),
    )
    .await
    .expect_err("unknown provider must fail");
    assert_eq!(err.code(), "not_found", "got: {err}");

    let out = invoke(
        &rig,
        "market.provision",
        json!({
            "provider": "mock-a",
            "plan_id": "m-2",
            "region": "r1",
            "name": "web-1",
        }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));

    // Nothing is ordered before the approval: the job parks at `create`.
    let state = wait_for(&rig.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "create".to_string()
        }
    );
    assert!(
        !mock.calls().iter().any(|c| c.starts_with("create")),
        "provider.create must not fire before approval: {:?}",
        mock.calls()
    );
    assert!(
        rig.inventory.list_vps().await.unwrap().is_empty(),
        "no inventory row may exist before approval"
    );

    rig.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // Exactly one provider order, after the gate.
    assert_eq!(
        mock.calls()
            .iter()
            .filter(|c| c.starts_with("create"))
            .count(),
        1,
        "provider.create must run exactly once: {:?}",
        mock.calls()
    );
    assert!(
        mock.calls().iter().any(|c| c == "create:m-2:r1:web-1"),
        "create carried the full spec: {:?}",
        mock.calls()
    );

    // The row exists with the generated key ref — key-only from birth.
    // Probe was best-effort: loopback is unreachable, the row keeps going
    // as `unreachable` and the job still succeeds.
    let rows = rig.inventory.list_vps().await.unwrap();
    assert_eq!(rows.len(), 1);
    let vps = &rows[0];
    assert_eq!(vps.name, "web-1");
    assert_eq!(vps.provider.as_deref(), Some("mock-a"));
    assert_eq!(vps.ip.to_string(), "127.0.0.1");
    assert_eq!(vps.ssh_user, "root");
    assert_eq!(vps.ssh_port, 22);
    let key_ref = vps.key_ref.as_ref().expect("key_ref set").0.clone();
    assert!(key_ref.starts_with("ssh_key:"), "key ref: {key_ref}");
    assert!(vps.password_ref.is_none(), "no password path");
    assert_eq!(
        vps.status,
        remotease_inventory::VpsStatus::Unreachable,
        "loopback box cannot probe — unreachable, tolerated"
    );

    // Job output names the row, the assigned ip, and the plan's price.
    let result = rig.jobs.result(job_id).await.unwrap().expect("job result");
    assert_eq!(result["ip"], json!("127.0.0.1"));
    assert_eq!(result["monthly_usd"], json!(12.0));
    assert_eq!(result["vps"]["id"], json!(vps.id));

    // ── market.destroy through the guest ──
    // `provider.delete` is job-scoped: the guest's in-job cap_call is
    // the only path that satisfies the scope check. A direct invoke of
    // market.destroy submits a job that parks at `destroy`.
    mock.push_delete(Ok(()));
    let out = invoke(
        &rig,
        "market.destroy",
        json!({ "provider": "mock-a", "server_id": "srv-1" }),
    )
    .await
    .unwrap();
    let destroy_job = JobId(out["job_id"].as_i64().expect("job_id"));
    let state = wait_for(&rig.jobs, destroy_job, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "destroy".to_string()
        }
    );
    assert!(
        !mock.calls().iter().any(|c| c == "delete:srv-1"),
        "provider.delete must not fire before approval: {:?}",
        mock.calls()
    );

    rig.jobs.approve(destroy_job).await.unwrap();
    let state = wait_for(&rig.jobs, destroy_job, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    assert!(
        mock.calls().iter().any(|c| c == "delete:srv-1"),
        "guest in-job cap_call carried job scope to provider.delete: {:?}",
        mock.calls()
    );
}

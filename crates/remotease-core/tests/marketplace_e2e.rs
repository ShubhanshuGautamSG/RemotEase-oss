//! M3 Task 11 e2e — the marketplace golden path driven through the
//! capability spine the way `remotease serve` wires it: platform caps +
//! `provider.*` caps + the `marketplace` app, all on one registry with
//! the real durable job runner, secrets store, and inventory database.
//!
//!   provider.list → provider.link → provider.plans (curated seed) →
//!   provider.sync (live merge) → market.search → market.provision →
//!   job parks at the `create` approval gate → approve → inventory row
//!   with key_ref (probe of the unroutable ip tolerated) →
//!   market.destroy job (gated at `destroy`) cleanup
//!
//! No provider HTTP ever runs: `provider.*` is backed by a scripted
//! `MockAdapter` injected through `AdapterRegistry::with_adapters` — the
//! same override point the cap tests use. The only real network touch is
//! the provision job's best-effort `ssh.probe` against the loopback ip
//! the mock reports, which fails fast and lands the row `unreachable`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use remotease_inventory::Inventory;
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_providers::mock::MockAdapter;
use remotease_providers::{
    AdapterRegistry, CreatedServer, ProviderAdapter, ProviderPlan, ProviderRegion, ServerStatus,
};
use remotease_registry::{Actor, CapabilityError, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const TOKEN: &str = "marketplace-e2e-token-material-x7q9";

/// The spine `open_platform` builds — same stores, same job runner,
/// same registration order — except the provider adapter registry is
/// the scripted mock set instead of `AdapterRegistry::new()`.
struct Rig {
    dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    inventory: Inventory,
}

async fn rig(mocks: Vec<Arc<MockAdapter>>) -> Rig {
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

    // The platform primitives the provision job calls.
    registry.register(Arc::new(remotease_platform_caps::SecretsNewKeyCapability));
    registry.register(Arc::new(remotease_platform_caps::VpsAddCapability));
    registry.register(Arc::new(remotease_platform_caps::VpsGetCapability));
    registry.register(Arc::new(remotease_platform_caps::VpsSetStatusCapability));
    registry.register(Arc::new(remotease_platform_caps::SshProbeCapability));

    // `provider.*` over the mock adapters — no provider HTTP anywhere.
    let adapters = AdapterRegistry::with_adapters(
        mocks
            .iter()
            .map(|m| m.clone() as Arc<dyn ProviderAdapter>)
            .collect(),
    );
    for cap in remotease_platform_caps::provider_capabilities(Arc::new(adapters)) {
        registry.register(cap);
    }

    // The app registers exactly as `open_platform` does natively.
    remotease_app_marketplace::register(&registry);

    Rig {
        dir,
        jobs,
        registry,
        inventory,
    }
}

async fn invoke(rig: &Rig, name: &str, input: Value) -> Result<Value, CapabilityError> {
    rig.registry.invoke(Actor::Human, name, input).await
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

/// The raw provider token must appear nowhere on disk — the database,
/// WAL, job logs, and the secrets blob are ciphertext-or-hash only.
fn assert_value_absent(dir: &Path, needle: &str) {
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        for entry in std::fs::read_dir(&p).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                    "raw secret found at rest in {}",
                    path.display()
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn marketplace_golden_path_link_sync_search_provision_delete() {
    let mock = Arc::new(
        MockAdapter::new("mock-a")
            .with_name("Mock Provider A")
            .with_regions(vec![ProviderRegion {
                id: "r1".to_owned(),
                name: "Region One".to_owned(),
            }])
            .with_curated(vec![
                plan("m-1", 1, 1.0, 25, 4.0, &["r1"]),
                plan("m-2", 2, 4.0, 40, 12.0, &["r1"]),
            ]),
    );
    let rig = rig(vec![mock.clone()]).await;

    // ── list: the catalog advertises the provider before any link ──
    let out = invoke(&rig, "provider.list", json!({})).await.unwrap();
    let providers = out.as_array().expect("provider.list is an array");
    let entry = providers
        .iter()
        .find(|p| p["id"] == "mock-a")
        .expect("mock-a listed");
    assert_eq!(entry["linked"], json!(false));
    assert_eq!(entry["regions"][0]["id"], json!("r1"));
    // No token material is ever exposed: list returns ids + metadata only.
    assert!(
        entry.get("token_ref").is_none() && !out.to_string().contains(TOKEN),
        "provider.list must not leak refs or material: {out}"
    );

    // ── link: token sealed under a token:* ref after validation ──
    mock.push_check_token(Ok(()));
    let out = invoke(
        &rig,
        "provider.link",
        json!({ "provider": "mock-a", "token": TOKEN }),
    )
    .await
    .unwrap();
    assert_eq!(
        out,
        json!({ "provider": "mock-a", "linked": true, "token_check": "ok" })
    );
    let out = invoke(&rig, "provider.list", json!({})).await.unwrap();
    let entry = out
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "mock-a")
        .unwrap();
    assert_eq!(entry["linked"], json!(true));
    assert_eq!(entry["token_check"], json!("ok"));

    // ── plans: the curated catalog seeds on first read, offline ──
    let out = invoke(&rig, "provider.plans", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().expect("plans array");
    assert_eq!(plans.len(), 2);
    assert!(
        plans.iter().all(|p| p["source"] == "curated"),
        "first read seeds curated rows: {plans:?}"
    );

    // ── sync: live rows merge over curated, never deleting it ──
    mock.push_fetch_plans(Ok(vec![
        plan("m-2", 2, 4.0, 40, 9.5, &["r1"]), // same id → overwrites to live
        plan("m-live", 4, 16.0, 80, 30.0, &["r2"]),
    ]));
    let out = invoke(&rig, "provider.sync", json!({})).await.unwrap();
    assert_eq!(out["synced"], json!(["mock-a"]));
    assert_eq!(out["errors"], json!([]));
    let out = invoke(&rig, "provider.plans", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().unwrap();
    let by_id = |id: &str| plans.iter().find(|p| p["id"] == id).unwrap();
    assert_eq!(by_id("m-1")["source"], json!("curated"));
    assert_eq!(by_id("m-2")["source"], json!("live"));
    assert_eq!(by_id("m-2")["price_monthly_usd"], json!(9.5));
    assert_eq!(by_id("m-live")["source"], json!("live"));

    // ── search: filters see the merged catalog, cheapest first ──
    let out = invoke(
        &rig,
        "market.search",
        json!({ "provider": "mock-a", "min_ram_gb": 8.0 }),
    )
    .await
    .unwrap();
    let plans = out["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0]["id"], json!("m-live"));
    assert_eq!(plans[0]["source"], json!("live"));

    // ── provision: durable job parks at the `create` approval gate ──
    mock.push_create(Ok(CreatedServer {
        server_id: "srv-1".to_owned(),
        ip: Some("127.0.0.1".to_owned()),
    }));
    mock.push_status(Ok(ServerStatus::Active {
        ip: "127.0.0.1".to_owned(),
    }));
    let out = invoke(
        &rig,
        "market.provision",
        json!({
            "provider": "mock-a",
            "plan_id": "m-live",
            "region": "r2",
            "name": "web-1",
        }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));

    let state = wait_for(&rig.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    assert_eq!(
        state,
        JobState::AwaitingApproval {
            step: "create".to_string()
        },
        "money moves only after the create gate is approved"
    );
    assert!(
        !mock.calls().iter().any(|c| c.starts_with("create")),
        "provider.create must not fire before approval: {:?}",
        mock.calls()
    );
    assert!(
        rig.inventory.list_vps().await.unwrap().is_empty(),
        "no inventory row before approval"
    );

    // ── approve → create → wait → key-only inventory row ──
    rig.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);
    assert_eq!(
        mock.calls()
            .iter()
            .filter(|c| c.starts_with("create"))
            .count(),
        1,
        "provider.create ran exactly once, after the gate: {:?}",
        mock.calls()
    );
    assert!(
        mock.calls().iter().any(|c| c == "create:m-live:r2:web-1"),
        "create carried the full spec: {:?}",
        mock.calls()
    );

    let rows = rig.inventory.list_vps().await.unwrap();
    assert_eq!(rows.len(), 1);
    let vps = &rows[0];
    assert_eq!(vps.name, "web-1");
    assert_eq!(vps.provider.as_deref(), Some("mock-a"));
    assert_eq!(vps.ip.to_string(), "127.0.0.1");
    assert_eq!(vps.ssh_user, "root");
    assert_eq!(vps.ssh_port, 22);
    let key_ref = vps.key_ref.as_ref().expect("key_ref set").0.clone();
    assert!(key_ref.starts_with("ssh_key:"), "key-only birth: {key_ref}");
    assert!(vps.password_ref.is_none(), "no password path");
    // ssh.probe of the mock's loopback ip fails fast and is tolerated.
    assert_eq!(
        vps.status,
        remotease_inventory::VpsStatus::Unreachable,
        "probe-skipped: unreachable is tolerated, not fatal"
    );

    let result = rig.jobs.result(job_id).await.unwrap().expect("job result");
    assert_eq!(result["ip"], json!("127.0.0.1"));
    assert_eq!(result["monthly_usd"], json!(30.0));
    assert_eq!(result["vps"]["id"], json!(vps.id));

    // ── provider.delete is job-scoped: a direct invoke is refused ──
    let err = invoke(
        &rig,
        "provider.delete",
        json!({ "provider": "mock-a", "server_id": "srv-1" }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, CapabilityError::PermissionDenied(_)),
        "delete outside a job must be refused: {err:?}"
    );
    assert!(
        !mock.calls().iter().any(|c| c == "delete:srv-1"),
        "refused delete never reached the adapter: {:?}",
        mock.calls()
    );

    // ── cleanup: market.destroy job, gated at `destroy` ──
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
        },
        "destroy parks at its gate before tearing down"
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
        "delete reached the adapter past the gate: {:?}",
        mock.calls()
    );

    // The linked token never landed anywhere on disk.
    assert_value_absent(rig.dir.path(), TOKEN);
}

/// A failed server never gets auto-deleted: a provider-side failure
/// fails the job and leaves the server_id in the log for manual cleanup
/// — deletion is always user-initiated via `market.destroy`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provision_failure_never_auto_deletes() {
    let mock = Arc::new(MockAdapter::new("mock-a").with_curated(vec![plan(
        "m-1",
        1,
        1.0,
        25,
        4.0,
        &["r1"],
    )]));
    let rig = rig(vec![mock.clone()]).await;
    mock.push_check_token(Ok(()));
    invoke(
        &rig,
        "provider.link",
        json!({ "provider": "mock-a", "token": TOKEN }),
    )
    .await
    .unwrap();

    // create succeeds but the server fails during provisioning.
    mock.push_create(Ok(CreatedServer {
        server_id: "srv-dead".to_owned(),
        ip: None,
    }));
    mock.push_status(Ok(ServerStatus::Failed("quota exceeded".to_owned())));

    let out = invoke(
        &rig,
        "market.provision",
        json!({
            "provider": "mock-a",
            "plan_id": "m-1",
            "region": "r1",
            "name": "doomed",
        }),
    )
    .await
    .unwrap();
    let job_id = JobId(out["job_id"].as_i64().expect("job_id"));

    wait_for(&rig.jobs, job_id, |s| {
        matches!(s, JobState::AwaitingApproval { .. })
    })
    .await;
    rig.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&rig.jobs, job_id, |s| matches!(s, JobState::Failed { .. })).await;
    let JobState::Failed { error } = state else {
        unreachable!()
    };
    assert!(
        error.contains("srv-dead") || error.contains("quota exceeded"),
        "failure names the server for manual cleanup: {error}"
    );

    assert!(
        !mock.calls().iter().any(|c| c.starts_with("delete")),
        "the job must never auto-delete: {:?}",
        mock.calls()
    );
    assert!(
        rig.inventory.list_vps().await.unwrap().is_empty(),
        "a failed provision adds no inventory row"
    );
}

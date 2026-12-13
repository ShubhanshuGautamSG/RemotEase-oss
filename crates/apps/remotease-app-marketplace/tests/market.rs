//! M3 Task 8 acceptance: `market.search` and `market.provision` — the
//! marketplace app's native capabilities driven through the registry
//! against a scripted `MockAdapter`. No provider HTTP ever runs: plans
//! come from the mock's curated catalog, and the provision job runs
//! through the real durable runner with approval gating the `create`
//! step — nothing is ordered before a human approves.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use remotease_app_marketplace::core::{self, CoreError, MarketPlan, SearchFilter};
use remotease_inventory::Inventory;
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_providers::mock::MockAdapter;
use remotease_providers::{
    AdapterRegistry, CreatedServer, LinodeAdapter, ProviderAdapter, ProviderPlan, ServerStatus,
};
use remotease_registry::{Actor, CapabilityError, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const TOKEN: &str = "provider-token-material-zzz999";

struct Harness {
    dir: TempDir,
    jobs: Jobs,
    registry: Registry,
    inventory: Inventory,
}

/// The platform the marketplace caps see: the primitives the provision
/// job calls (`secrets.new_key`, `inventory.vps.*`, `ssh.probe`) plus the
/// `provider.*` caps backed by the scripted mocks — never a real adapter.
async fn harness(mocks: Vec<Arc<MockAdapter>>) -> Harness {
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
    remotease_app_marketplace::register(&registry);

    Harness {
        dir,
        jobs,
        registry,
        inventory,
    }
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

/// Seal the canned TOKEN for `provider` — the mock's validate response is
/// queued here so linking is one call.
async fn link(h: &Harness, mock: &MockAdapter, provider: &str) {
    mock.push_check_token(Ok(()));
    invoke(
        h,
        "provider.link",
        json!({ "provider": provider, "token": TOKEN }),
    )
    .await
    .unwrap();
}

/// The raw token must appear nowhere on disk — DB, WAL, secrets blob are
/// all ciphertext-or-hash only.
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

fn mplan(
    provider: &str,
    id: &str,
    vcpus: u32,
    ram_gb: f64,
    disk_gb: u32,
    price: f64,
    regions: &[&str],
) -> MarketPlan {
    MarketPlan {
        provider: provider.to_owned(),
        id: id.to_owned(),
        name: format!("plan-{id}"),
        vcpus,
        ram_gb,
        disk_gb,
        price_by_region: std::collections::BTreeMap::new(),
        price_monthly_usd: price,
        regions: regions.iter().map(|r| r.to_string()).collect(),
        source: None,
        fetched_at: None,
        catalog_verified_at: None,
        stale: false,
    }
}

// ── core: pure filter/sort + input parsing ──────────────────────────

#[test]
fn search_filter_sorts_price_asc_then_ram_desc() {
    let plans = vec![
        mplan("p", "expensive", 2, 8.0, 40, 20.0, &["r1"]),
        mplan("p", "cheap-big-ram", 4, 16.0, 40, 10.0, &["r1"]),
        mplan("p", "cheap-small-ram", 2, 4.0, 40, 10.0, &["r1"]),
    ];
    let out = core::search_filter(plans, &SearchFilter::default());
    let ids: Vec<&str> = out.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["cheap-big-ram", "cheap-small-ram", "expensive"]);
}

#[test]
fn search_filter_matches_provider_and_region() {
    let plans = vec![
        mplan("do", "a", 2, 4.0, 40, 10.0, &["nyc", "fra"]),
        mplan("do", "b", 2, 4.0, 40, 10.0, &["nyc"]),
        mplan("hz", "c", 2, 4.0, 40, 10.0, &["fra"]),
    ];
    let out = core::search_filter(
        plans,
        &SearchFilter {
            provider: Some("do".to_string()),
            region: Some("fra".to_string()),
            ..Default::default()
        },
    );
    let ids: Vec<&str> = out.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["a"]);
}

#[test]
fn search_filter_enforces_minimums_and_price_cap() {
    let plans = vec![
        mplan("p", "weak", 1, 1.0, 25, 4.0, &["r1"]),
        mplan("p", "thin-disk", 4, 8.0, 40, 12.0, &["r1"]),
        mplan("p", "too-expensive", 4, 8.0, 80, 30.0, &["r1"]),
        mplan("p", "fits", 4, 8.0, 80, 12.0, &["r1"]),
    ];
    let out = core::search_filter(
        plans,
        &SearchFilter {
            min_vcpu: Some(4),
            min_ram_gb: Some(8.0),
            min_disk_gb: Some(80),
            max_price_usd: Some(12.0),
            ..Default::default()
        },
    );
    let ids: Vec<&str> = out.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["fits"]);
}

#[test]
fn search_input_parses_optional_fields() {
    let f = core::search_input(&json!({})).unwrap();
    assert!(f.provider.is_none() && f.min_vcpu.is_none());
    let f = core::search_input(&json!({
        "provider": "do",
        "region": "fra",
        "min_vcpu": 4,
        "min_ram_gb": 8.0,
        "min_disk_gb": 80,
        "max_price_usd": 12.5,
    }))
    .unwrap();
    assert_eq!(f.provider.as_deref(), Some("do"));
    assert_eq!(f.region.as_deref(), Some("fra"));
    assert_eq!(f.min_vcpu, Some(4));
    assert_eq!(f.min_ram_gb, Some(8.0));
    assert_eq!(f.min_disk_gb, Some(80));
    assert_eq!(f.max_price_usd, Some(12.5));
}

#[test]
fn provision_input_requires_all_fields() {
    let full = json!({"provider": "do", "plan_id": "p", "region": "r", "name": "n"});
    let parsed = core::provision_input(&full).unwrap();
    assert_eq!(parsed.provider, "do");
    assert_eq!(parsed.plan_id, "p");
    assert_eq!(parsed.region, "r");
    assert_eq!(parsed.name, "n");

    for field in ["provider", "plan_id", "region", "name"] {
        let mut broken = full.clone();
        broken.as_object_mut().unwrap().remove(field);
        match core::provision_input(&broken) {
            Err(CoreError::InvalidInput(_)) => {}
            other => panic!("missing {field} must be InvalidInput, got {other:?}"),
        }
    }
}

// ── market.search through the provider.plans primitive ─────────────

#[tokio::test]
async fn market_search_filters_the_cached_catalog() {
    let mock = Arc::new(MockAdapter::new("mock-a").with_curated(vec![
        plan("m-1", 1, 1.0, 25, 4.0, &["r1"]),
        plan("m-2", 2, 4.0, 40, 12.0, &["r1"]),
        plan("m-3", 4, 16.0, 80, 30.0, &["r2"]),
    ]));
    let h = harness(vec![mock]).await;

    // Unfiltered (but provider-scoped): everything, sorted price asc.
    let out = invoke(&h, "market.search", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().expect("plans array");
    assert_eq!(plans.len(), 3);
    assert_eq!(plans[0]["id"], json!("m-1"));
    assert_eq!(plans[0]["provider"], json!("mock-a"));

    // Region + spec minimums + price cap compose.
    let out = invoke(
        &h,
        "market.search",
        json!({ "provider": "mock-a", "region": "r2" }),
    )
    .await
    .unwrap();
    assert_eq!(out["plans"].as_array().unwrap().len(), 1);
    assert_eq!(out["plans"][0]["id"], json!("m-3"));

    let out = invoke(
        &h,
        "market.search",
        json!({ "provider": "mock-a", "min_vcpu": 2, "max_price_usd": 12.0 }),
    )
    .await
    .unwrap();
    let plans = out["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0]["id"], json!("m-2"));

    // The unfiltered search reaches every registered provider's cache.
    let out = invoke(&h, "market.search", json!({})).await.unwrap();
    assert_eq!(out["plans"].as_array().unwrap().len(), 3);

    // An unknown provider id is an error, not an empty list.
    let err = invoke(&h, "market.search", json!({ "provider": "nope" }))
        .await
        .expect_err("unknown provider must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");
}

// ── market.provision: the approval-gated job ────────────────────────

#[tokio::test]
async fn provision_parks_at_create_then_provisions_end_to_end() {
    let mock = Arc::new(MockAdapter::new("mock-a").with_curated(vec![plan(
        "m-2",
        2,
        4.0,
        40,
        12.0,
        &["r1"],
    )]));
    let h = harness(vec![mock.clone()]).await;
    link(&h, &mock, "mock-a").await;

    // The provider order succeeds but the box lands on loopback — the
    // best-effort ssh.probe fails fast and the job still completes.
    mock.push_create(Ok(CreatedServer {
        server_id: "srv-1".to_owned(),
        ip: Some("127.0.0.1".to_owned()),
    }));
    mock.push_status(Ok(ServerStatus::Active {
        ip: "127.0.0.1".to_owned(),
    }));

    let out = invoke(
        &h,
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
    let state = wait_for(&h.jobs, job_id, |s| {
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
        h.inventory.list_vps().await.unwrap().is_empty(),
        "no inventory row may exist before approval"
    );

    h.jobs.approve(job_id).await.unwrap();
    let state = wait_for(&h.jobs, job_id, |s| matches!(s, JobState::Done)).await;
    assert_eq!(state, JobState::Done);

    // Exactly one provider order, after the gate; wait polled status once.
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

    // The row exists with the generated key ref — key-only from birth,
    // no password path. Probe was best-effort: loopback is unreachable,
    // the row keeps going as `unreachable` and the job still succeeds.
    let rows = h.inventory.list_vps().await.unwrap();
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
    let result = h.jobs.result(job_id).await.unwrap().expect("job result");
    assert_eq!(result["ip"], json!("127.0.0.1"));
    assert_eq!(result["monthly_usd"], json!(12.0));
    assert_eq!(result["vps"]["id"], json!(vps.id));

    // The linked token never landed anywhere on disk.
    assert_value_absent(h.dir.path(), TOKEN);
}

#[tokio::test]
async fn provision_rejects_unknown_provider_and_plan() {
    let mock = Arc::new(MockAdapter::new("mock-a").with_curated(vec![plan(
        "m-2",
        2,
        4.0,
        40,
        12.0,
        &["r1"],
    )]));
    let h = harness(vec![mock]).await;

    // Unknown provider: the provider.plans lookup denies with not_found.
    let err = invoke(
        &h,
        "market.provision",
        json!({ "provider": "nope", "plan_id": "m-2", "region": "r1", "name": "x" }),
    )
    .await
    .expect_err("unknown provider must fail");
    assert_eq!(err.code(), "not_found", "got: {err}");

    // Unknown plan id on a real provider: no doomed job is submitted.
    let err = invoke(
        &h,
        "market.provision",
        json!({ "provider": "mock-a", "plan_id": "m-99", "region": "r1", "name": "x" }),
    )
    .await
    .expect_err("unknown plan must fail");
    assert_eq!(err.code(), "not_found", "got: {err}");

    assert!(
        h.jobs.list().await.unwrap().is_empty(),
        "rejected inputs must not leave job rows"
    );
}

#[tokio::test]
async fn market_provision_is_flagged_destructive_and_long_running() {
    let h = harness(vec![Arc::new(MockAdapter::new("mock-a"))]).await;
    let metas = h.registry.list(&Actor::Human);
    let meta = |name: &str| {
        metas
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("{name} is not registered"))
    };
    // Ordering a server spends real money — the capability is flagged so
    // callers know it submits an approval-gated durable job.
    assert!(meta("market.provision").flags.destructive);
    assert!(meta("market.provision").flags.long_running);
    assert!(!meta("market.search").flags.destructive);
}

// ── catalog staleness honesty (M8 task 5) ────────────────────────────

#[tokio::test]
async fn market_search_surfaces_curated_linode_plans_with_stale_flag() {
    // Unauthenticated catalog: with no linked provider, `market.search`
    // still returns the bundled Linode plans — honestly flagged `stale`
    // when the catalog's verified_at is older than the TTL, never
    // presented as live pricing.
    let linode = Arc::new(
        MockAdapter::new("linode")
            .with_curated(LinodeAdapter.curated_plans())
            .with_catalog_verified_at(Some(1_600_000_000)),
    );
    let h = harness(vec![linode]).await;

    let out = invoke(&h, "market.search", json!({ "provider": "linode" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().expect("plans array");
    assert_eq!(plans.len(), 10, "curated Linode catalog rows");
    assert!(
        plans.iter().all(|p| p["provider"] == json!("linode")),
        "every row is linode: {plans:?}"
    );
    assert!(
        plans.iter().all(|p| p["stale"] == json!(true)),
        "stale flag rides through market.search: {plans:?}"
    );
    assert!(
        plans
            .iter()
            .all(|p| p["catalog_verified_at"] == json!(1_600_000_000)),
        "verified_at rides through market.search: {plans:?}"
    );
    assert_eq!(plans[0]["id"], json!("g6-nanode-1"), "cheapest first");
}

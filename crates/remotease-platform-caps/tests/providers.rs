//! M3 Task 6+7 acceptance: the `provider.*` capabilities — `provider.list`,
//! `provider.link`, `provider.plans`, `provider.sync`, `provider.create`,
//! `provider.status`, `provider.wait`, `provider.delete` — driven entirely
//! through the registry against scripted `MockAdapter`s. No provider HTTP
//! ever runs here; tokens enter as `token:*` refs and material is resolved
//! only inside the caps, host-side.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_providers::mock::MockAdapter;
use remotease_providers::{
    AdapterRegistry, CreatedServer, ProviderAdapter, ProviderError, ProviderPlan, ProviderRegion,
    ServerStatus,
};
use remotease_registry::{Actor, CapabilityError, JobRun, NoopJobs, Registry, StepStatus};
use remotease_secrets::{SecretKind, SecretStore};
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const TOKEN: &str = "provider-token-material-abc123";

struct Harness {
    dir: TempDir,
    registry: Registry,
    inventory: Inventory,
    secrets: Arc<SecretStore>,
}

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
    let registry = Registry::new(inventory.clone(), secrets.clone(), Arc::new(NoopJobs));
    let adapters = AdapterRegistry::with_adapters(
        mocks
            .iter()
            .map(|m| m.clone() as Arc<dyn ProviderAdapter>)
            .collect(),
    );
    for cap in remotease_platform_caps::provider_capabilities(Arc::new(adapters)) {
        registry.register(cap);
    }
    Harness {
        dir,
        registry,
        inventory,
        secrets,
    }
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

/// Minimal `JobRun` — `gate_passed` mirrors whether the job has already
/// passed a gated approval checkpoint, which the lifecycle caps
/// (`provider.create`/`provider.delete`) require.
struct ScopeJob {
    gate_passed: bool,
}

#[async_trait]
impl JobRun for ScopeJob {
    async fn checkpoint(&self, _step: &str) -> Result<(), CapabilityError> {
        Ok(())
    }
    async fn log(&self, _line: &str) -> Result<(), CapabilityError> {
        Ok(())
    }
    async fn step(&self, _name: &str, _status: StepStatus) -> Result<(), CapabilityError> {
        Ok(())
    }
    fn gate_passed(&self) -> bool {
        self.gate_passed
    }
}

/// Invoke as an approved job's handler would: the CallCtx carries a
/// JobRun whose approval gate has passed, the way the runner's dispatch
/// builds it after `approve` releases a destructive checkpoint.
async fn invoke_in_job(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry
        .invoke_scoped(
            Actor::Human,
            Some(Arc::new(ScopeJob { gate_passed: true })),
            name,
            input,
        )
        .await
}

/// The raw token must appear nowhere on disk — DB, WAL, secrets blob are
/// all ciphertext-or-hash only. (Same sweep `tests/primitives.rs` runs.)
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

/// Seal the canned TOKEN for `provider` — queues the adapter's validate
/// response itself so linking a mock is one call.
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

fn plan(id: &str, vcpus: u32, ram_gb: f32, price: f64) -> ProviderPlan {
    ProviderPlan {
        id: id.to_owned(),
        name: format!("plan-{id}"),
        vcpus,
        ram_gb,
        disk_gb: 40,
        price_by_region: std::collections::BTreeMap::new(),
        price_monthly_usd: price,
        regions: vec!["r1".to_owned()],
    }
}

#[tokio::test]
async fn provider_list_shows_adapters_and_link_state() {
    let mock = Arc::new(
        MockAdapter::new("mock-a").with_regions(vec![ProviderRegion {
            id: "r1".to_owned(),
            name: "Region One".to_owned(),
        }]),
    );
    let h = harness(vec![mock.clone()]).await;

    let out = invoke(&h, "provider.list", json!({})).await.unwrap();
    let rows = out.as_array().expect("provider.list returns an array");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!("mock-a"));
    assert_eq!(rows[0]["name"], json!("Mock Provider"));
    assert_eq!(rows[0]["linked"], json!(false));
    assert_eq!(
        rows[0]["regions"],
        json!([{ "id": "r1", "name": "Region One" }])
    );

    // After linking, the same listing flips `linked` — never exposes the ref.
    mock.push_check_token(Ok(()));
    invoke(
        &h,
        "provider.link",
        json!({ "provider": "mock-a", "token": TOKEN }),
    )
    .await
    .unwrap();
    let out = invoke(&h, "provider.list", json!({})).await.unwrap();
    assert_eq!(out[0]["linked"], json!(true));
    assert_eq!(out[0]["token_check"], json!("ok"));
    assert!(!out.to_string().contains(TOKEN));
}

#[tokio::test]
async fn provider_link_stores_token_ref_and_validates() {
    let mock = Arc::new(MockAdapter::new("mock-a"));
    mock.push_check_token(Ok(()));
    let h = harness(vec![mock.clone()]).await;

    let out = invoke(
        &h,
        "provider.link",
        json!({ "provider": "mock-a", "token": TOKEN }),
    )
    .await
    .unwrap();
    assert_eq!(out["provider"], json!("mock-a"));
    assert_eq!(out["linked"], json!(true));
    assert_eq!(out["token_check"], json!("ok"));

    // The adapter saw exactly one validation call.
    assert_eq!(mock.calls(), vec!["check_token".to_string()]);

    // Inventory holds an opaque token:* ref; resolving it host-side gives
    // back the material — the only place it exists.
    let token_ref = h
        .inventory
        .provider_link("mock-a")
        .await
        .unwrap()
        .expect("link row");
    assert!(
        token_ref.0.starts_with("token:"),
        "token ref: {}",
        token_ref.0
    );
    let material = h.secrets.resolve(&token_ref).unwrap();
    assert_eq!(&material[..], TOKEN.as_bytes());

    // Raw material at rest anywhere is a leak.
    assert_value_absent(h.dir.path(), TOKEN);

    // Re-linking replaces the ref rather than stacking rows — and the
    // superseded token secret is deleted, not orphaned.
    mock.push_check_token(Ok(()));
    invoke(
        &h,
        "provider.link",
        json!({ "provider": "mock-a", "token": "token-two" }),
    )
    .await
    .unwrap();
    let new_ref = h.inventory.provider_link("mock-a").await.unwrap().unwrap();
    assert_ne!(token_ref.0, new_ref.0);
    assert_eq!(h.inventory.list_provider_links().await.unwrap().len(), 1);
    assert!(
        h.secrets.resolve(&token_ref).is_err(),
        "superseded token secret must be deleted"
    );
    assert_eq!(&h.secrets.resolve(&new_ref).unwrap()[..], b"token-two");
}

#[tokio::test]
async fn provider_unlink_removes_row_and_secret() {
    let mock = Arc::new(MockAdapter::new("mock-a"));
    let h = harness(vec![mock.clone()]).await;
    link(&h, &mock, "mock-a").await;
    let token_ref = h
        .inventory
        .provider_link("mock-a")
        .await
        .unwrap()
        .expect("link row");

    let out = invoke(&h, "provider.unlink", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    assert_eq!(out["provider"], json!("mock-a"));
    assert_eq!(out["linked"], json!(false));

    assert!(h.inventory.provider_link("mock-a").await.unwrap().is_none());
    assert!(
        h.secrets.resolve(&token_ref).is_err(),
        "unlinked token secret must be deleted"
    );
    assert!(h.secrets.list().is_empty(), "no orphaned token secret");

    // Unlinking an unlinked provider is NotFound, not a silent no-op.
    let err = invoke(&h, "provider.unlink", json!({ "provider": "mock-a" }))
        .await
        .expect_err("unlinked provider must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");

    // After unlink the provider reads as unlinked again.
    let out = invoke(&h, "provider.list", json!({})).await.unwrap();
    assert_eq!(out[0]["linked"], json!(false));
}

#[tokio::test]
async fn provider_link_rejects_bad_token_and_stores_no_row() {
    let mock = Arc::new(MockAdapter::new("mock-a"));
    mock.push_check_token(Err(ProviderError::unauthorized("bad token")));
    let h = harness(vec![mock]).await;

    let err = invoke(
        &h,
        "provider.link",
        json!({ "provider": "mock-a", "token": TOKEN }),
    )
    .await
    .expect_err("rejected token must deny");
    assert_eq!(err.code(), "invalid_input", "got: {err}");
    // The provider's own sanitized detail surfaces — never the token.
    assert!(
        err.to_string().contains("rejected") && err.to_string().contains("mock-a"),
        "error should name the provider rejection: {err}"
    );
    assert!(
        !err.to_string().contains(TOKEN),
        "error echoed token: {err}"
    );

    // No provider_links row and no orphaned secret left behind.
    assert!(h.inventory.provider_link("mock-a").await.unwrap().is_none());
    assert!(
        h.secrets.list().is_empty(),
        "rejected link orphaned a secret"
    );

    let err = invoke(
        &h,
        "provider.link",
        json!({ "provider": "no-such", "token": TOKEN }),
    )
    .await
    .expect_err("unknown provider must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");
}

#[tokio::test]
async fn provider_link_unreachable_saves_with_pending_check() {
    let mock = Arc::new(MockAdapter::new("mock-a"));
    // An unreachable/flaky provider can't prove the token bad — the link
    // still saves, flagged pending so the UI can badge it.
    mock.push_check_token(Err(ProviderError::transport("connect timeout")));
    let h = harness(vec![mock.clone()]).await;

    let out = invoke(
        &h,
        "provider.link",
        json!({ "provider": "mock-a", "token": TOKEN }),
    )
    .await
    .unwrap();
    assert_eq!(out["linked"], json!(true));
    assert_eq!(out["token_check"], json!("pending"));

    // The row exists, the token stays sealed and resolvable — pending is
    // "unproven", not "rejected": ops run and fail on their own errors.
    let token_ref = h
        .inventory
        .provider_link("mock-a")
        .await
        .unwrap()
        .expect("pending link still saves a row");
    assert_eq!(
        &h.secrets.resolve(&token_ref).unwrap()[..],
        TOKEN.as_bytes()
    );

    let out = invoke(&h, "provider.list", json!({})).await.unwrap();
    assert_eq!(out[0]["linked"], json!(true));
    assert_eq!(out[0]["token_check"], json!("pending"));

    // A later successful re-check upgrades the row to ok.
    mock.push_check_token(Ok(()));
    let out = invoke(
        &h,
        "provider.link",
        json!({ "provider": "mock-a", "token": TOKEN }),
    )
    .await
    .unwrap();
    assert_eq!(out["token_check"], json!("ok"));
    let out = invoke(&h, "provider.list", json!({})).await.unwrap();
    assert_eq!(out[0]["token_check"], json!("ok"));
}

#[tokio::test]
async fn provider_plans_returns_seeded_curated_rows() {
    let mock = Arc::new(
        MockAdapter::new("mock-a")
            .with_curated(vec![plan("m-1", 1, 1.0, 4.0), plan("m-2", 2, 4.0, 12.0)]),
    );
    let h = harness(vec![mock]).await;

    let out = invoke(&h, "provider.plans", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0]["id"], json!("m-1"));
    assert_eq!(plans[0]["provider"], json!("mock-a"));
    assert_eq!(plans[0]["source"], json!("curated"));
    assert_eq!(plans[1]["vcpus"], json!(2));
    assert_eq!(plans[1]["price_monthly_usd"], json!(12.0));

    // Reading again must not duplicate rows, and the unfiltered read sees
    // the same cache.
    let out = invoke(&h, "provider.plans", json!({})).await.unwrap();
    assert_eq!(out["plans"].as_array().unwrap().len(), 2);

    // Unknown provider id is an error, not an empty list — a typo'd filter
    // must not look like "no plans exist".
    let err = invoke(&h, "provider.plans", json!({ "provider": "nope" }))
        .await
        .expect_err("unknown provider must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");
}

#[tokio::test]
async fn provider_sync_merges_live_over_curated_and_survives_errors() {
    let a = Arc::new(
        MockAdapter::new("mock-a")
            .with_curated(vec![plan("m-1", 1, 1.0, 4.0), plan("m-2", 2, 4.0, 12.0)]),
    );
    let b = Arc::new(MockAdapter::new("mock-b"));
    let h = harness(vec![a.clone(), b.clone()]).await;

    // Link only mock-a; mock-b stays unlinked and is skipped silently.
    a.push_check_token(Ok(()));
    invoke(
        &h,
        "provider.link",
        json!({ "provider": "mock-a", "token": TOKEN }),
    )
    .await
    .unwrap();

    // Live data: m-1 re-priced, m-9 brand new. m-2 has no live row and
    // keeps its curated baseline.
    a.push_fetch_plans(Ok(vec![
        plan("m-1", 1, 1.0, 3.5),
        plan("m-9", 8, 32.0, 60.0),
    ]));
    let out = invoke(&h, "provider.sync", json!({})).await.unwrap();
    assert_eq!(out["synced"], json!(["mock-a"]));
    assert_eq!(out["errors"], json!([]));

    let out = invoke(&h, "provider.plans", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 3);
    let m1 = plans.iter().find(|p| p["id"] == "m-1").unwrap();
    assert_eq!(m1["source"], json!("live"));
    assert_eq!(m1["price_monthly_usd"], json!(3.5));
    let m2 = plans.iter().find(|p| p["id"] == "m-2").unwrap();
    assert_eq!(m2["source"], json!("curated"));
    let m9 = plans.iter().find(|p| p["id"] == "m-9").unwrap();
    assert_eq!(m9["source"], json!("live"));

    // An adapter error lands in `errors`, other providers keep going, and
    // the previous live rows are not wiped by a failed fetch.
    a.push_fetch_plans(Err(ProviderError::RateLimited));
    let out = invoke(&h, "provider.sync", json!({})).await.unwrap();
    assert_eq!(out["synced"], json!([]));
    let errors = out["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["provider"], json!("mock-a"));

    let out = invoke(&h, "provider.plans", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    assert_eq!(out["plans"].as_array().unwrap().len(), 3);

    // Unlinked provider: skipped silently — never a fetch, never an error.
    let out = invoke(&h, "provider.sync", json!({ "provider": "mock-b" }))
        .await
        .unwrap();
    assert_eq!(out["synced"], json!([]));
    assert_eq!(out["errors"], json!([]));
    assert!(b.calls().is_empty());

    let err = invoke(&h, "provider.sync", json!({ "provider": "nope" }))
        .await
        .expect_err("unknown provider must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");
}

#[tokio::test]
async fn provider_sync_replaces_stale_live_rows() {
    let a = Arc::new(MockAdapter::new("mock-a").with_curated(vec![plan("m-1", 1, 1.0, 4.0)]));
    let h = harness(vec![a.clone()]).await;
    a.push_check_token(Ok(()));
    invoke(
        &h,
        "provider.link",
        json!({ "provider": "mock-a", "token": TOKEN }),
    )
    .await
    .unwrap();

    // First sync brings live m-9; second sync drops it — clear_live then
    // upsert, so a removed plan disappears instead of going stale.
    a.push_fetch_plans(Ok(vec![plan("m-9", 8, 32.0, 60.0)]));
    invoke(&h, "provider.sync", json!({})).await.unwrap();
    a.push_fetch_plans(Ok(vec![]));
    let out = invoke(&h, "provider.sync", json!({})).await.unwrap();
    assert_eq!(out["synced"], json!(["mock-a"]));

    let out = invoke(&h, "provider.plans", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1, "stale live rows cleared, curated kept");
    assert_eq!(plans[0]["id"], json!("m-1"));
    assert_eq!(plans[0]["source"], json!("curated"));

    // The stored secret kind is Token, not a password/key slot.
    let token_ref = h.inventory.provider_link("mock-a").await.unwrap().unwrap();
    let meta = h
        .secrets
        .list()
        .into_iter()
        .find(|m| m.secret_ref == token_ref)
        .expect("token secret");
    assert_eq!(meta.kind, SecretKind::Token);
}

// --- Task 7: provider.create / status / wait / delete --------------------

#[tokio::test]
async fn provider_lifecycle_create_wait_status_delete() {
    let mock = Arc::new(MockAdapter::new("mock-a"));
    let h = harness(vec![mock.clone()]).await;
    link(&h, &mock, "mock-a").await;

    // Out of a job, create is refused before it can touch the adapter.
    let err = invoke(
        &h,
        "provider.create",
        json!({
            "provider": "mock-a",
            "plan_id": "m-2",
            "region": "r1",
            "name": "web-1",
            "ssh_pubkey": "ssh-ed25519 AAAAC3NzaC web-1"
        }),
    )
    .await
    .expect_err("create outside a job must be refused");
    assert_eq!(err.code(), "permission_denied", "got: {err}");

    // create hands the full spec to the adapter; ip absent until assigned.
    mock.push_create(Ok(CreatedServer {
        server_id: "srv-1".to_owned(),
        ip: None,
    }));
    let out = invoke_in_job(
        &h,
        "provider.create",
        json!({
            "provider": "mock-a",
            "plan_id": "m-2",
            "region": "r1",
            "name": "web-1",
            "ssh_pubkey": "ssh-ed25519 AAAAC3NzaC web-1"
        }),
    )
    .await
    .unwrap();
    assert_eq!(out["server_id"], json!("srv-1"));
    assert!(out.get("ip").is_none(), "no ip yet: {out}");

    // wait polls until Active — one real 5s poll interval between Pending
    // and Active.
    mock.push_status(Ok(ServerStatus::Pending));
    mock.push_status(Ok(ServerStatus::Active {
        ip: "203.0.113.9".to_owned(),
    }));
    let out = invoke(
        &h,
        "provider.wait",
        json!({ "provider": "mock-a", "server_id": "srv-1", "timeout_secs": 60 }),
    )
    .await
    .unwrap();
    assert_eq!(out["status"], json!("active"));
    assert_eq!(out["ip"], json!("203.0.113.9"));

    mock.push_status(Ok(ServerStatus::Pending));
    let out = invoke(
        &h,
        "provider.status",
        json!({ "provider": "mock-a", "server_id": "srv-1" }),
    )
    .await
    .unwrap();
    assert_eq!(out["status"], json!("pending"));
    assert!(out.get("ip").is_none(), "pending has no ip: {out}");

    mock.push_delete(Ok(()));
    let out = invoke_in_job(
        &h,
        "provider.delete",
        json!({ "provider": "mock-a", "server_id": "srv-1" }),
    )
    .await
    .unwrap();
    assert_eq!(out["deleted"], json!(true));

    assert_eq!(
        mock.calls(),
        vec![
            "check_token".to_string(),
            "create:m-2:r1:web-1".to_string(),
            "status:srv-1".to_string(),
            "status:srv-1".to_string(),
            "status:srv-1".to_string(),
            "delete:srv-1".to_string(),
        ]
    );

    // The whole lifecycle resolved the token only host-side.
    assert_value_absent(h.dir.path(), TOKEN);
}

#[tokio::test]
async fn provider_lifecycle_requires_linked_provider() {
    let mock = Arc::new(MockAdapter::new("mock-a"));
    let h = harness(vec![mock.clone()]).await;

    for (cap, input) in [
        (
            "provider.create",
            json!({
                "provider": "mock-a",
                "plan_id": "m-1",
                "region": "r1",
                "name": "n",
                "ssh_pubkey": "ssh-ed25519 AAAA"
            }),
        ),
        (
            "provider.status",
            json!({ "provider": "mock-a", "server_id": "srv-1" }),
        ),
        (
            "provider.wait",
            json!({ "provider": "mock-a", "server_id": "srv-1" }),
        ),
        (
            "provider.delete",
            json!({ "provider": "mock-a", "server_id": "srv-1" }),
        ),
    ] {
        let err = match invoke_in_job(&h, cap, input).await {
            Err(e) => e,
            Ok(v) => panic!("{cap} on an unlinked provider must fail, got {v}"),
        };
        assert_eq!(err.code(), "not_found", "{cap}: {err}");
    }
    assert!(
        mock.calls().is_empty(),
        "no adapter call may fire without a link"
    );

    // An unknown provider id is NotFound too, not a silent empty result.
    let err = invoke(
        &h,
        "provider.status",
        json!({ "provider": "nope", "server_id": "s" }),
    )
    .await
    .expect_err("unknown provider must be NotFound");
    assert_eq!(err.code(), "not_found", "got: {err}");
}

#[tokio::test]
async fn provider_wait_errors_name_last_status() {
    let mock = Arc::new(MockAdapter::new("mock-a"));
    let h = harness(vec![mock.clone()]).await;
    link(&h, &mock, "mock-a").await;

    // timeout_secs 0: one poll, then the deadline is already behind us —
    // the error must name the last observed status.
    mock.push_status(Ok(ServerStatus::Pending));
    let err = invoke(
        &h,
        "provider.wait",
        json!({ "provider": "mock-a", "server_id": "srv-1", "timeout_secs": 0 }),
    )
    .await
    .expect_err("exhausted deadline must error");
    assert_eq!(err.code(), "internal", "got: {err}");
    assert!(err.to_string().contains("pending"), "got: {err}");

    // A terminal Failed status surfaces immediately with the provider's
    // (token-free) failure message.
    mock.push_status(Ok(ServerStatus::Failed("quota exceeded".to_owned())));
    let err = invoke(
        &h,
        "provider.wait",
        json!({ "provider": "mock-a", "server_id": "srv-1", "timeout_secs": 60 }),
    )
    .await
    .expect_err("failed server must error");
    assert_eq!(err.code(), "internal", "got: {err}");
    assert!(err.to_string().contains("quota exceeded"), "got: {err}");

    // The same Failed shape through provider.status.
    mock.push_status(Ok(ServerStatus::Failed("quota exceeded".to_owned())));
    let out = invoke(
        &h,
        "provider.status",
        json!({ "provider": "mock-a", "server_id": "srv-1" }),
    )
    .await
    .unwrap();
    assert_eq!(out["status"], json!("failed"));
    assert_eq!(out["error"], json!("quota exceeded"));
}

#[tokio::test]
async fn provider_create_maps_adapter_errors() {
    let mock = Arc::new(MockAdapter::new("mock-a"));
    let h = harness(vec![mock.clone()]).await;
    link(&h, &mock, "mock-a").await;

    mock.push_create(Err(ProviderError::unauthorized("bad token")));
    let err = invoke_in_job(
        &h,
        "provider.create",
        json!({
            "provider": "mock-a",
            "plan_id": "m-1",
            "region": "r1",
            "name": "n",
            "ssh_pubkey": "ssh-ed25519 AAAA"
        }),
    )
    .await
    .expect_err("rejected token must deny");
    assert_eq!(err.code(), "permission_denied", "got: {err}");
}

#[tokio::test]
async fn provider_create_and_delete_are_flagged_destructive() {
    let h = harness(vec![Arc::new(MockAdapter::new("mock-a"))]).await;
    let metas = h.registry.list(&Actor::Human);
    let meta = |name: &str| {
        metas
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("{name} is not registered"))
    };
    // create spends money, delete destroys infrastructure — both must be
    // marked so they only run inside approval-gated jobs.
    assert!(meta("provider.create").flags.destructive);
    assert!(meta("provider.delete").flags.destructive);
    assert!(!meta("provider.status").flags.destructive);
    assert!(!meta("provider.wait").flags.destructive);
    // wait parks a job for up to 10 minutes — long-running, not destructive.
    assert!(meta("provider.wait").flags.long_running);
}

// --- M8 Task 5: catalog staleness honesty ----------------------------------

#[tokio::test]
async fn provider_plans_report_catalog_verified_at_and_stale() {
    let old = Arc::new(
        MockAdapter::new("old")
            .with_curated(vec![plan("m-1", 1, 1.0, 4.0)])
            .with_catalog_verified_at(Some(1_600_000_000)),
    );
    let unver = Arc::new(MockAdapter::new("unver").with_curated(vec![plan("m-2", 2, 4.0, 12.0)]));
    let h = harness(vec![old, unver]).await;

    // A curated catalog verified years ago must not read as live pricing.
    let out = invoke(&h, "provider.plans", json!({ "provider": "old" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0]["catalog_verified_at"], json!(1_600_000_000));
    assert_eq!(plans[0]["stale"], json!(true));

    // No verification timestamp at all is stale too — and the key is
    // absent rather than a fabricated value.
    let out = invoke(&h, "provider.plans", json!({ "provider": "unver" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1);
    assert!(
        plans[0].get("catalog_verified_at").is_none(),
        "unverifiable catalog must not carry a timestamp: {}",
        plans[0]
    );
    assert_eq!(plans[0]["stale"], json!(true));
}

#[tokio::test]
async fn provider_plans_live_rows_verify_at_sync_time() {
    let fresh = Arc::new(
        MockAdapter::new("fresh")
            .with_curated(vec![plan("m-1", 1, 1.0, 4.0)])
            .with_catalog_verified_at(Some(1_600_000_000)),
    );
    let h = harness(vec![fresh.clone()]).await;

    // Curated row: stale from the adapter's old verified_at …
    let out = invoke(&h, "provider.plans", json!({ "provider": "fresh" }))
        .await
        .unwrap();
    assert_eq!(out["plans"][0]["stale"], json!(true));

    // … but a live sync's fetched_at is itself a verification: the live
    // row shadows the curated one and reports fresh.
    fresh.push_check_token(Ok(()));
    invoke(
        &h,
        "provider.link",
        json!({ "provider": "fresh", "token": TOKEN }),
    )
    .await
    .unwrap();
    fresh.push_fetch_plans(Ok(vec![plan("m-1", 1, 1.0, 4.5)]));
    invoke(&h, "provider.sync", json!({ "provider": "fresh" }))
        .await
        .unwrap();

    let out = invoke(&h, "provider.plans", json!({ "provider": "fresh" }))
        .await
        .unwrap();
    let plans = out["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0]["source"], json!("live"));
    assert_eq!(plans[0]["stale"], json!(false));
    let verified = plans[0]["catalog_verified_at"]
        .as_i64()
        .expect("live row carries catalog_verified_at");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(
        (now - verified) < 60,
        "live verification is the sync instant: {verified} vs {now}"
    );
}

#[tokio::test]
async fn provider_preflight_is_a_read_only_report() {
    let mock = Arc::new(MockAdapter::new("mock-a"));
    let h = harness(vec![mock.clone()]).await;
    link(&h, &mock, "mock-a").await;

    // The default adapter report proves the token.
    mock.push_check_token(Ok(()));
    let out = invoke(&h, "provider.preflight", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["items"][0]["label"], json!("Credentials"));
    assert_eq!(out["items"][0]["ok"], json!(true));

    // A rejected token is reported as a failing item, not a thrown error.
    mock.push_check_token(Err(remotease_providers::ProviderError::unauthorized(
        "nope",
    )));
    let out = invoke(&h, "provider.preflight", json!({ "provider": "mock-a" }))
        .await
        .unwrap();
    assert_eq!(out["ok"], json!(false));
    assert!(out["items"][0]["detail"].as_str().unwrap().contains("nope"));

    // Unlinked / unknown providers are refused.
    assert!(
        invoke(&h, "provider.preflight", json!({ "provider": "nope" }))
            .await
            .is_err()
    );

    let metas = h.registry.list(&Actor::Human);
    let m = metas
        .iter()
        .find(|m| m.name == "provider.preflight")
        .unwrap();
    assert!(!m.flags.destructive);
}

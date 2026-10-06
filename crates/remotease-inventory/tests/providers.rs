use remotease_inventory::{Inventory, InventoryError, MarketPlanSource};
use remotease_secrets::SecretRef;
use serde_json::{Value, json};

/// Open a fresh inventory; the returned tempdir must be held for the test's
/// duration so the db file isn't deleted out from under the pool.
async fn open() -> (tempfile::TempDir, Inventory) {
    let dir = tempfile::tempdir().unwrap();
    let inv = Inventory::open(&dir.path().join("inventory.db"))
        .await
        .unwrap();
    (dir, inv)
}

fn plan(id: &str, price: f64) -> Value {
    json!({
        "id": id,
        "name": format!("Plan {id}"),
        "vcpus": 2,
        "ram_gb": 4.0,
        "disk_gb": 80,
        "price_monthly_usd": price,
        "regions": ["fra1"],
    })
}

#[tokio::test]
async fn link_unlink_list_round_trip() {
    let (_dir, inv) = open().await;

    assert!(inv.provider_link("digitalocean").await.unwrap().is_none());
    assert!(inv.list_provider_links().await.unwrap().is_empty());

    let do_ref = SecretRef("token:01JTESTDO".to_string());
    inv.link_provider(
        "digitalocean",
        &do_ref,
        remotease_inventory::token_check::OK,
    )
    .await
    .unwrap();
    inv.link_provider(
        "hetzner",
        &SecretRef("token:01JTESTHZ".to_string()),
        remotease_inventory::token_check::PENDING,
    )
    .await
    .unwrap();

    // The ref round-trips opaquely for the host-side caller that resolves it.
    assert_eq!(
        inv.provider_link("digitalocean").await.unwrap(),
        Some(do_ref.clone())
    );

    // list returns provider ids only — refs never leave the table in bulk.
    let ids = inv.list_provider_links().await.unwrap();
    assert_eq!(ids, vec!["digitalocean", "hetzner"]);
    for id in &ids {
        assert!(!id.starts_with("token:"), "ref leaked into id list: {id}");
    }

    // token_check round-trips with the link, no refs attached.
    let checks = inv.provider_token_checks().await.unwrap();
    assert_eq!(
        checks,
        vec![
            ("digitalocean".to_string(), "ok".to_string()),
            ("hetzner".to_string(), "pending".to_string()),
        ]
    );

    // Re-linking replaces the ref AND the check verdict.
    let new_ref = SecretRef("token:01JTESTDO2".to_string());
    inv.link_provider(
        "digitalocean",
        &new_ref,
        remotease_inventory::token_check::PENDING,
    )
    .await
    .unwrap();
    assert_eq!(
        inv.provider_link("digitalocean").await.unwrap(),
        Some(new_ref)
    );
    assert_eq!(inv.list_provider_links().await.unwrap().len(), 2);
    assert_eq!(inv.provider_token_checks().await.unwrap()[0].1, "pending");

    // A use-time rejection can degrade a link without deleting it.
    inv.set_provider_token_check("digitalocean", remotease_inventory::token_check::REJECTED)
        .await
        .unwrap();
    assert_eq!(inv.provider_token_checks().await.unwrap()[0].1, "rejected");

    inv.unlink_provider("digitalocean").await.unwrap();
    assert!(inv.provider_link("digitalocean").await.unwrap().is_none());
    assert_eq!(inv.list_provider_links().await.unwrap(), vec!["hetzner"]);

    // Unlinking a missing provider is a no-op.
    inv.unlink_provider("digitalocean").await.unwrap();
    assert_eq!(inv.list_provider_links().await.unwrap(), vec!["hetzner"]);
}

#[tokio::test]
async fn market_plan_upsert_and_query() {
    let (_dir, inv) = open().await;

    inv.upsert_market_plan(
        "digitalocean",
        "s-2vcpu-4gb",
        &plan("s-2vcpu-4gb", 24.0),
        MarketPlanSource::Curated,
    )
    .await
    .unwrap();
    inv.upsert_market_plan(
        "hetzner",
        "cx32",
        &plan("cx32", 15.11),
        MarketPlanSource::Curated,
    )
    .await
    .unwrap();

    let all = inv.market_plans(None).await.unwrap();
    assert_eq!(all.len(), 2);
    // Deterministic order: provider, then plan_id.
    assert_eq!(all[0].provider, "digitalocean");
    assert_eq!(all[1].provider, "hetzner");

    let do_only = inv.market_plans(Some("digitalocean")).await.unwrap();
    assert_eq!(do_only.len(), 1);
    let row = &do_only[0];
    assert_eq!(row.provider, "digitalocean");
    assert_eq!(row.plan_id, "s-2vcpu-4gb");
    assert_eq!(row.source, MarketPlanSource::Curated);
    assert_eq!(row.plan["price_monthly_usd"], json!(24.0));
    assert_eq!(row.plan["vcpus"], json!(2));
    assert!(!row.fetched_at.is_empty());

    assert!(
        inv.market_plans(Some("vultr")).await.unwrap().is_empty(),
        "unseeded provider should return no rows"
    );
}

#[tokio::test]
async fn live_upsert_overwrites_same_key_curated_row() {
    let (_dir, inv) = open().await;

    inv.upsert_market_plan(
        "digitalocean",
        "s-2vcpu-4gb",
        &plan("s-2vcpu-4gb", 24.0),
        MarketPlanSource::Curated,
    )
    .await
    .unwrap();

    // A live sync reporting the same (provider, plan_id) replaces the row.
    inv.upsert_market_plan(
        "digitalocean",
        "s-2vcpu-4gb",
        &plan("s-2vcpu-4gb", 22.5),
        MarketPlanSource::Live,
    )
    .await
    .unwrap();

    let rows = inv.market_plans(Some("digitalocean")).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, MarketPlanSource::Live);
    assert_eq!(rows[0].plan["price_monthly_usd"], json!(22.5));
}

#[tokio::test]
async fn clear_live_plans_keeps_curated() {
    let (_dir, inv) = open().await;

    inv.upsert_market_plan(
        "digitalocean",
        "curated-plan",
        &plan("curated-plan", 10.0),
        MarketPlanSource::Curated,
    )
    .await
    .unwrap();
    inv.upsert_market_plan(
        "digitalocean",
        "live-plan",
        &plan("live-plan", 9.0),
        MarketPlanSource::Live,
    )
    .await
    .unwrap();
    inv.upsert_market_plan(
        "hetzner",
        "live-hz",
        &plan("live-hz", 8.0),
        MarketPlanSource::Live,
    )
    .await
    .unwrap();

    inv.clear_live_plans("digitalocean").await.unwrap();

    let do_rows = inv.market_plans(Some("digitalocean")).await.unwrap();
    assert_eq!(do_rows.len(), 1);
    assert_eq!(do_rows[0].plan_id, "curated-plan");
    assert_eq!(do_rows[0].source, MarketPlanSource::Curated);

    // Other providers' live rows are untouched.
    let hz_rows = inv.market_plans(Some("hetzner")).await.unwrap();
    assert_eq!(hz_rows.len(), 1);
    assert_eq!(hz_rows[0].source, MarketPlanSource::Live);

    // Clearing again is a no-op.
    inv.clear_live_plans("digitalocean").await.unwrap();
    assert_eq!(inv.market_plans(None).await.unwrap().len(), 2);
}

#[tokio::test]
async fn market_plan_source_check_rejects_unknown_source() {
    let (_dir, inv) = open().await;

    // The CHECK constraint rejects sources outside curated|live.
    let err = sqlx::query(
        "INSERT INTO market_plans (provider, plan_id, json, source, fetched_at)
         VALUES ('digitalocean', 'bogus', '{}', 'bogus', '0')",
    )
    .execute(inv.pool())
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("CHECK"),
        "expected CHECK violation, got {err}"
    );
}

#[tokio::test]
async fn corrupt_plan_json_errors() {
    let (_dir, inv) = open().await;

    inv.upsert_market_plan(
        "digitalocean",
        "ok",
        &plan("ok", 1.0),
        MarketPlanSource::Curated,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE market_plans SET json = 'not json' WHERE plan_id = 'ok'")
        .execute(inv.pool())
        .await
        .unwrap();

    assert!(matches!(
        inv.market_plans(None).await.unwrap_err(),
        InventoryError::Corrupt(_)
    ));
}

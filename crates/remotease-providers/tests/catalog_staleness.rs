//! Catalog staleness honesty (M8 task 5): the shared `catalog::is_stale`
//! boundary rule plus every bundled adapter exposing its catalog's
//! `verified_at` stamp, and `linode` registered in the production
//! `AdapterRegistry`.

use std::time::{SystemTime, UNIX_EPOCH};

use remotease_providers::catalog::{CATALOG_TTL_SECS, is_stale};
use remotease_providers::{
    AdapterRegistry, DigitalOceanAdapter, HetznerAdapter, LinodeAdapter, OracleAdapter,
    ProviderAdapter, VultrAdapter,
};

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[test]
fn is_stale_flags_absent_and_older_than_ttl() {
    let now = now();
    // Absent verification is never presented as fresh.
    assert!(is_stale(None, now));
    // Newer than the TTL is fresh; older is stale; exactly at the
    // boundary still counts as verified.
    assert!(!is_stale(Some(now), now));
    assert!(!is_stale(Some(now - CATALOG_TTL_SECS), now));
    assert!(is_stale(Some(now - CATALOG_TTL_SECS - 1), now));
    // A timestamp in the future (clock skew) is fresh, not an error.
    assert!(!is_stale(Some(now + 60), now));
}

#[test]
fn every_bundled_catalog_carries_verified_at() {
    for adapter in [
        &DigitalOceanAdapter as &dyn ProviderAdapter,
        &HetznerAdapter,
        &VultrAdapter,
        &LinodeAdapter,
        &OracleAdapter,
    ] {
        let ts = adapter
            .catalog_verified_at()
            .unwrap_or_else(|| panic!("{} catalog has no verified_at", adapter.id()));
        assert!(ts > 0, "{} verified_at must be unix seconds", adapter.id());
    }
}

#[test]
fn production_registry_includes_linode() {
    let registry = AdapterRegistry::new();
    let linode = registry
        .get("linode")
        .expect("linode is a production adapter");
    assert_eq!(linode.name(), "Linode");
    assert!(!linode.curated_plans().is_empty());
    assert!(!linode.regions().is_empty());
    assert!(
        registry
            .list()
            .iter()
            .any(|m| m.id == "linode" && m.name == "Linode")
    );
}

//! Task 4 acceptance: `remotease_app_utilities::register` installs the
//! `util.gh_runner.*` capability trio on the registry. The bodies are
//! stubs until Tasks 6–8 land; this test only proves the names exist.

use std::sync::Arc;

use remotease_inventory::Inventory;
use remotease_registry::{Actor, NoopJobs, Registry};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use tempfile::tempdir;

#[tokio::test]
async fn registers_the_gh_runner_capability_trio() {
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
    let registry = Registry::new(inventory, secrets, Arc::new(NoopJobs));
    remotease_app_utilities::register(&registry);
    let names: Vec<String> = registry
        .list(&Actor::Human)
        .into_iter()
        .map(|c| c.name)
        .collect();
    for want in [
        "util.gh_runner.setup",
        "util.gh_runner.status",
        "util.gh_runner.remove",
    ] {
        assert!(
            names.contains(&want.to_string()),
            "missing capability {want}: {names:?}"
        );
    }
}

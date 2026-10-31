//! The adapter catalog: one registry, all providers behind `Arc`.

use std::sync::Arc;

use crate::ProviderAdapter;

/// What `provider.list` needs to describe an adapter without instantiating a
/// call path: id + display name. Regions/plans come from the adapter itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterMeta {
    pub id: &'static str,
    pub name: String,
}

/// All known provider adapters. Cheap to clone — it's one `Vec<Arc>`.
#[derive(Clone, Default)]
pub struct AdapterRegistry {
    adapters: Vec<Arc<dyn ProviderAdapter>>,
}

impl AdapterRegistry {
    /// The production catalog. Real adapters (digitalocean/hetzner/vultr) are
    /// registered here by their own tasks; the `stub` adapter is present only
    /// under the `test-support` feature.
    pub fn new() -> Self {
        let adapters: Vec<Arc<dyn ProviderAdapter>> = vec![
            Arc::new(crate::digitalocean::DigitalOceanAdapter),
            Arc::new(crate::hetzner::HetznerAdapter),
            Arc::new(crate::linode::LinodeAdapter),
            Arc::new(crate::oracle::OracleAdapter),
            Arc::new(crate::vultr::VultrAdapter),
            #[cfg(feature = "test-support")]
            Arc::new(crate::mock::StubAdapter),
        ];
        Self { adapters }
    }

    /// A registry over exactly `adapters` — tests inject `MockAdapter` this
    /// way. Requires the `test-support` feature.
    #[cfg(feature = "test-support")]
    pub fn with_adapters(adapters: Vec<Arc<dyn ProviderAdapter>>) -> Self {
        Self { adapters }
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn ProviderAdapter>> {
        self.adapters.iter().find(|a| a.id() == id).cloned()
    }

    pub fn list(&self) -> Vec<AdapterMeta> {
        self.adapters
            .iter()
            .map(|a| AdapterMeta {
                id: a.id(),
                name: a.name().to_string(),
            })
            .collect()
    }
}

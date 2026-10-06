//! Test support: a canned `StubAdapter` (placeholder in `AdapterRegistry::new`
//! until the real adapters land) and a scripted `MockAdapter` whose queued
//! responses drive cap/job tests without any provider HTTP.
//!
//! Compiled only under the `test-support` feature.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;

use crate::{
    CreateSpec, CreatedServer, HttpClient, LinkedToken, ProviderAdapter, ProviderError,
    ProviderPlan, ProviderRegion, ServerStatus,
};

fn unscripted(method: &str) -> ProviderError {
    ProviderError::Transport(format!("MockAdapter: no queued response for {method}"))
}

/// A fixed canned adapter. Registered by `AdapterRegistry::new()` under
/// `test-support` so `list()` is never empty in test builds.
pub struct StubAdapter;

#[async_trait]
impl ProviderAdapter for StubAdapter {
    fn id(&self) -> &'static str {
        "stub"
    }

    fn name(&self) -> &'static str {
        "Stub Provider"
    }

    fn curated_plans(&self) -> Vec<ProviderPlan> {
        vec![ProviderPlan {
            id: "stub-1".to_owned(),
            name: "Stub 1GB".to_owned(),
            vcpus: 1,
            ram_gb: 1.0,
            disk_gb: 25,
            price_by_region: std::collections::BTreeMap::new(),
            price_monthly_usd: 5.0,
            regions: vec!["stub-fra".to_owned()],
        }]
    }

    fn regions(&self) -> Vec<ProviderRegion> {
        vec![ProviderRegion {
            id: "stub-fra".to_owned(),
            name: "Stub Frankfurt".to_owned(),
        }]
    }

    async fn check_token(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn fetch_plans(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
    ) -> Result<Vec<ProviderPlan>, ProviderError> {
        Ok(self.curated_plans())
    }

    async fn create(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
        _spec: &CreateSpec,
    ) -> Result<CreatedServer, ProviderError> {
        Ok(CreatedServer {
            server_id: "stub-srv-1".to_owned(),
            ip: Some("203.0.113.10".to_owned()),
        })
    }

    async fn status(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
        _server_id: &str,
    ) -> Result<ServerStatus, ProviderError> {
        Ok(ServerStatus::Active {
            ip: "203.0.113.10".to_owned(),
        })
    }

    async fn delete(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
        _server_id: &str,
    ) -> Result<(), ProviderError> {
        Ok(())
    }
}

/// A scripted adapter: push results per method; each call pops the next queued
/// one (unscripted calls fail loudly) and is recorded in [`MockAdapter::calls`]
/// so tests can assert ordering — e.g. `create` fired exactly once after an
/// approval gate.
#[derive(Debug)]
pub struct MockAdapter {
    id: &'static str,
    name: &'static str,
    curated: Vec<ProviderPlan>,
    regions: Vec<ProviderRegion>,
    catalog_verified_at: Option<i64>,
    check_token: Mutex<VecDeque<Result<(), ProviderError>>>,
    fetch_plans: Mutex<VecDeque<Result<Vec<ProviderPlan>, ProviderError>>>,
    create: Mutex<VecDeque<Result<CreatedServer, ProviderError>>>,
    status: Mutex<VecDeque<Result<ServerStatus, ProviderError>>>,
    delete: Mutex<VecDeque<Result<(), ProviderError>>>,
    calls: Mutex<Vec<String>>,
}

impl MockAdapter {
    pub fn new(id: &'static str) -> Self {
        Self {
            id,
            name: "Mock Provider",
            curated: Vec::new(),
            regions: Vec::new(),
            catalog_verified_at: None,
            check_token: Mutex::new(VecDeque::new()),
            fetch_plans: Mutex::new(VecDeque::new()),
            create: Mutex::new(VecDeque::new()),
            status: Mutex::new(VecDeque::new()),
            delete: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn with_name(mut self, name: &'static str) -> Self {
        self.name = name;
        self
    }

    pub fn with_curated(mut self, plans: Vec<ProviderPlan>) -> Self {
        self.curated = plans;
        self
    }

    pub fn with_regions(mut self, regions: Vec<ProviderRegion>) -> Self {
        self.regions = regions;
        self
    }

    /// Stamp the mock's curated catalog — `None` mimics a catalog with
    /// no `verified_at` (its rows report `stale`).
    pub fn with_catalog_verified_at(mut self, verified_at: Option<i64>) -> Self {
        self.catalog_verified_at = verified_at;
        self
    }

    pub fn push_check_token(&self, r: Result<(), ProviderError>) {
        self.check_token.lock().unwrap().push_back(r);
    }

    pub fn push_fetch_plans(&self, r: Result<Vec<ProviderPlan>, ProviderError>) {
        self.fetch_plans.lock().unwrap().push_back(r);
    }

    pub fn push_create(&self, r: Result<CreatedServer, ProviderError>) {
        self.create.lock().unwrap().push_back(r);
    }

    pub fn push_status(&self, r: Result<ServerStatus, ProviderError>) {
        self.status.lock().unwrap().push_back(r);
    }

    pub fn push_delete(&self, r: Result<(), ProviderError>) {
        self.delete.lock().unwrap().push_back(r);
    }

    /// Every recorded call, in order: `method:arg-summary` strings.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn pop<T>(
        queue: &Mutex<VecDeque<Result<T, ProviderError>>>,
        method: &str,
    ) -> Result<T, ProviderError> {
        queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(unscripted(method)))
    }
}

#[async_trait]
impl ProviderAdapter for MockAdapter {
    fn id(&self) -> &'static str {
        self.id
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn curated_plans(&self) -> Vec<ProviderPlan> {
        self.curated.clone()
    }

    fn regions(&self) -> Vec<ProviderRegion> {
        self.regions.clone()
    }

    fn catalog_verified_at(&self) -> Option<i64> {
        self.catalog_verified_at
    }

    async fn check_token(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
    ) -> Result<(), ProviderError> {
        self.record("check_token".to_owned());
        Self::pop(&self.check_token, "check_token")
    }

    async fn fetch_plans(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
    ) -> Result<Vec<ProviderPlan>, ProviderError> {
        self.record("fetch_plans".to_owned());
        Self::pop(&self.fetch_plans, "fetch_plans")
    }

    async fn create(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
        spec: &CreateSpec,
    ) -> Result<CreatedServer, ProviderError> {
        self.record(format!(
            "create:{}:{}:{}",
            spec.plan_id, spec.region, spec.name
        ));
        Self::pop(&self.create, "create")
    }

    async fn status(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
        server_id: &str,
    ) -> Result<ServerStatus, ProviderError> {
        self.record(format!("status:{server_id}"));
        Self::pop(&self.status, "status")
    }

    async fn delete(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
        server_id: &str,
    ) -> Result<(), ProviderError> {
        self.record(format!("delete:{server_id}"));
        Self::pop(&self.delete, "delete")
    }
}

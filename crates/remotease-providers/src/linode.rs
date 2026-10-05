//! Linode adapter — `https://api.linode.com/v4`.
//!
//! Every async trait method is a thin HTTP wrapper around a pure `parse_*`
//! function, so the response mapping is exercised by fixture tests with no
//! HTTP at all. Provider tokens only ever leave this module inside the
//! `Authorization: Bearer` header that [`HttpClient`] attaches.
//!
//! Linode's instance create accepts `authorized_keys` inline (raw public
//! keys), so unlike the DO/Vultr/Hetzner adapters there is no key-upload
//! dance — the spec's pubkey goes straight into the create body. The API
//! does require a `root_pass` on image deploys: [`generate_root_pass`]
//! produces a random throwaway per call — it is used once, never stored,
//! logged, or returned. Key-only SSH stays the only configured login
//! path.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::catalog::Catalog;
use crate::{
    CreateSpec, CreatedServer, HttpClient, LinkedToken, ProviderAdapter, ProviderError,
    ProviderPlan, ProviderRegion, ServerStatus, check,
};

/// Production API base. Fixture tests override it via
/// `HttpClient::with_base_url`.
const API_BASE: &str = "https://api.linode.com/v4";

/// Linode's public image id for Ubuntu 24.04 LTS — stable by convention
/// (`linode/ubuntu24.04`), no lookup call needed.
const UBUNTU_IMAGE: &str = "linode/ubuntu24.04";

/// Shared-CPU classes surfaced in the marketplace: Nanode (`nanode`) and
/// Linode shared (`standard`). Dedicated, premium, high-mem, and GPU
/// types are not cheap-VPS plans and are filtered out.
const SHARED_CLASSES: [&str; 2] = ["nanode", "standard"];

/// Linode list endpoints page at `?page=` up to `pages` — with
/// `page_size=500` the whole types catalog is one page, but the loop
/// stays honest for any API that shrinks it.
const MAX_PAGES: u64 = 50;

/// The Linode adapter. Stateless — all state lives in call args.
pub struct LinodeAdapter;

/// The bundled curated catalog (`catalog/linode.json`), parsed once.
/// List prices as of 2026-10-05 (`verified_at`); live `provider.sync`
/// rows supersede these when a token is linked.
static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../catalog/linode.json"))
        .expect("bundled linode catalog parses")
});

fn transport(err: reqwest::Error) -> ProviderError {
    // reqwest error strings carry the URL, never request headers — the bearer
    // token cannot leak through this path.
    ProviderError::transport(err.to_string())
}

async fn json_body(response: reqwest::Response) -> Result<Value, ProviderError> {
    let status = response.status().as_u16();
    response
        .json::<Value>()
        .await
        .map_err(|_| ProviderError::api(status, "response was not valid JSON"))
}

impl LinodeAdapter {
    async fn get_json(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        path: &str,
    ) -> Result<Value, ProviderError> {
        let url = http.url(API_BASE, path);
        let response = http.get(&url, token).send().await.map_err(transport)?;
        json_body(check(response, token).await?).await
    }

    /// Fetch every page of a Linode list endpoint (`page`/`pages` in the
    /// response envelope) and merge the items under `key` into one array.
    async fn get_paginated(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        first_path: &str,
        key: &str,
    ) -> Result<Vec<Value>, ProviderError> {
        let mut items: Vec<Value> = Vec::new();
        for page in (1u64..).take(MAX_PAGES as usize) {
            let body = self
                .get_json(http, token, &format!("{first_path}&page={page}"))
                .await?;
            if let Some(arr) = body.get(key).and_then(Value::as_array) {
                items.extend(arr.iter().cloned());
            }
            let pages = body.get("pages").and_then(Value::as_u64).unwrap_or(1);
            if page >= pages {
                break;
            }
        }
        Ok(items)
    }
}

/// `GET /regions` body → regions that can actually host a Linode — edge
/// sites (`ge-*`) carry no `Linodes` capability and are dropped.
pub fn parse_regions(body: &Value) -> Vec<ProviderRegion> {
    body.get("data")
        .and_then(Value::as_array)
        .map(|regions| {
            regions
                .iter()
                .filter(|r| {
                    r.get("capabilities")
                        .and_then(Value::as_array)
                        .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some("Linodes")))
                })
                .filter_map(|r| {
                    Some(ProviderRegion {
                        id: r.get("id")?.as_str()?.to_owned(),
                        name: r.get("label")?.as_str()?.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `GET /linode/types` body → plans. Only shared-CPU classes (`nanode`,
/// `standard`) are surfaced — dedicated, premium, high-mem, and GPU rows
/// are dropped — and each plan's `regions` is the full known set (shared
/// types deploy in every core region) while `region_prices` become
/// `price_by_region`, intersected with `known_regions` so unknown region
/// ids never leak into a plan.
pub fn parse_types(body: &Value, known_regions: &[ProviderRegion]) -> Vec<ProviderPlan> {
    let known: HashSet<&str> = known_regions.iter().map(|r| r.id.as_str()).collect();
    let all_regions: Vec<String> = known_regions.iter().map(|r| r.id.clone()).collect();
    body.get("data")
        .and_then(Value::as_array)
        .map(|types| {
            types
                .iter()
                .filter(|t| {
                    t.get("class")
                        .and_then(Value::as_str)
                        .is_some_and(|c| SHARED_CLASSES.contains(&c))
                })
                .filter_map(|t| {
                    let id = t.get("id")?.as_str()?;
                    let price = t.pointer("/price/monthly")?.as_f64()?;
                    if price <= 0.0 {
                        return None;
                    }
                    let vcpus = t.get("vcpus")?.as_u64()? as u32;
                    // Linode reports memory and disk in MiB; ProviderPlan
                    // is GiB / GB.
                    let ram_gb = t.get("memory")?.as_f64()? as f32 / 1024.0;
                    let disk_gb = t.get("disk")?.as_u64()? / 1024;
                    let name = t
                        .get("label")
                        .and_then(Value::as_str)
                        .filter(|l| !l.is_empty())
                        .unwrap_or(id)
                        .to_owned();
                    let price_by_region: BTreeMap<String, f64> = t
                        .get("region_prices")
                        .and_then(Value::as_array)
                        .map(|entries| {
                            entries
                                .iter()
                                .filter_map(|e| {
                                    let region = e.get("id")?.as_str()?;
                                    let monthly = e.get("monthly")?.as_f64()?;
                                    known.contains(region).then(|| (region.to_owned(), monthly))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(ProviderPlan {
                        id: id.to_owned(),
                        name,
                        vcpus,
                        ram_gb,
                        disk_gb: disk_gb as u32,
                        price_monthly_usd: price,
                        price_by_region,
                        regions: all_regions.clone(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A random throwaway `root_pass` for instance create — Linode's API
/// requires one on image deploys. Generated per call, used once, never
/// persisted or returned; the platform's auth path is the SSH key in
/// `authorized_keys` only.
pub fn generate_root_pass() -> String {
    use rand::Rng;
    rand::rng()
        .sample_iter(&rand::distr::Alphanumeric)
        .take(48)
        .map(char::from)
        .collect()
}

/// `POST /linode/instances` request body: key-only auth on Ubuntu
/// 24.04. `root_pass` is the required-but-throwaway field — callers pass
/// [`generate_root_pass`] output and discard it.
pub fn create_request_body(spec: &CreateSpec, root_pass: &str) -> Value {
    json!({
        "region": spec.region,
        "type": spec.plan_id,
        "label": spec.name,
        "image": UBUNTU_IMAGE,
        "authorized_keys": [spec.ssh_pubkey],
        "root_pass": root_pass,
        "backups_enabled": false,
    })
}

/// The first public IPv4 on a Linode object, when assigned — an empty
/// `ipv4` array means the instance has none yet.
fn public_ipv4(linode: &Value) -> Option<String> {
    linode
        .get("ipv4")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|ip| !ip.is_empty())
        .map(str::to_owned)
}

/// `POST /linode/instances` response → [`CreatedServer`]. Linode returns
/// the instance object unwrapped (no envelope) with a numeric `id`.
pub fn parse_instance_created(body: &Value) -> Result<CreatedServer, ProviderError> {
    let server_id = body
        .get("id")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_owned))
        })
        .ok_or_else(|| ProviderError::api(200, "linode response missing id"))?;
    Ok(CreatedServer {
        server_id,
        ip: public_ipv4(body),
    })
}

/// `GET /linode/instances/{id}` response → provisioning state. `running`
/// with a public IPv4 is `Active`; `running`-without-IP and the
/// transitional states are `Pending`; anything else is a terminal
/// `Failed` so `provider.wait` doesn't park forever on an instance that
/// will never come up.
pub fn parse_instance_status(body: &Value) -> ServerStatus {
    match body.get("status").and_then(Value::as_str).unwrap_or("") {
        "running" => match public_ipv4(body) {
            Some(ip) => ServerStatus::Active { ip },
            None => ServerStatus::Pending,
        },
        "provisioning" | "booting" | "rebooting" | "rebuilding" | "migrating" | "restoring"
        | "resizing" | "cloning" | "backup_restore" | "shutting_down" | "stopping" => {
            ServerStatus::Pending
        }
        other => ServerStatus::Failed(format!("linode status {other}")),
    }
}

#[async_trait]
impl ProviderAdapter for LinodeAdapter {
    fn id(&self) -> &'static str {
        "linode"
    }

    fn name(&self) -> &'static str {
        "Linode"
    }

    fn curated_plans(&self) -> Vec<ProviderPlan> {
        CATALOG.plans.clone()
    }

    fn regions(&self) -> Vec<ProviderRegion> {
        CATALOG.regions.clone()
    }

    fn catalog_verified_at(&self) -> Option<i64> {
        CATALOG.verified_at
    }

    async fn validate_token(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<(), ProviderError> {
        self.get_json(http, token, "/profile").await.map(|_| ())
    }

    async fn fetch_plans(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<Vec<ProviderPlan>, ProviderError> {
        let items = self
            .get_paginated(http, token, "/linode/types?page_size=500", "data")
            .await?;
        let merged = json!({ "data": items });
        Ok(parse_types(&merged, &self.regions()))
    }

    async fn create(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        spec: &CreateSpec,
    ) -> Result<CreatedServer, ProviderError> {
        let url = http.url(API_BASE, "/linode/instances");
        let body = create_request_body(spec, &generate_root_pass());
        let response = http
            .post_json(&url, token, &body)
            .send()
            .await
            .map_err(transport)?;
        parse_instance_created(&json_body(check(response, token).await?).await?)
    }

    async fn status(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<ServerStatus, ProviderError> {
        let body = self
            .get_json(http, token, &format!("/linode/instances/{server_id}"))
            .await?;
        Ok(parse_instance_status(&body))
    }

    async fn delete(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<(), ProviderError> {
        let url = http.url(API_BASE, &format!("/linode/instances/{server_id}"));
        let response = http.delete(&url, token).send().await.map_err(transport)?;
        check(response, token).await?;
        Ok(())
    }
}

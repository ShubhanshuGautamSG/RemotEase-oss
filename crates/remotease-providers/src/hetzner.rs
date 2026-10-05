//! Hetzner Cloud adapter — `https://api.hetzner.cloud/v1`.
//!
//! Every async trait method is a thin HTTP wrapper around a pure `parse_*`
//! function, so the response mapping is exercised by fixture tests with no
//! HTTP at all. Provider tokens only ever leave this module inside the
//! `Authorization: Bearer` header that [`HttpClient`] attaches.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    CreateSpec, CreatedServer, HttpClient, LinkedToken, ProviderAdapter, ProviderError,
    ProviderPlan, ProviderRegion, ServerStatus, check,
};

/// Production API base. Fixture tests override it via
/// `HttpClient::with_base_url`.
const API_BASE: &str = "https://api.hetzner.cloud/v1";

/// Hetzner image slug for Ubuntu 24.04 LTS.
const UBUNTU_IMAGE: &str = "ubuntu-24.04";

/// `name` prefix on keys uploaded by [`HetznerAdapter::ensure_ssh_key`] so
/// they're recognizable in the Hetzner console.
const SSH_KEY_PREFIX: &str = "remotease";

/// Safety bound on pagination loops — a misbehaving API that never ends
/// its `next` links must not spin a sync forever.
const MAX_PAGES: u64 = 50;

/// Hetzner bills in EUR; `ProviderPlan` prices are USD. This is a fixed
/// curated conversion, not a live FX quote — a marketplace price-compare
/// approximation that `provider.sync` refreshes from the same source.
pub const EUR_USD: f64 = 1.10;

/// The Hetzner adapter. Stateless — all state lives in call args.
pub struct HetznerAdapter;

/// The bundled curated catalog (`catalog/hetzner.json`), parsed once.
/// List prices as of 2026-10; live `provider.sync` rows supersede these when
/// a token is linked.
#[derive(Deserialize)]
struct Catalog {
    regions: Vec<ProviderRegion>,
    plans: Vec<ProviderPlan>,
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../catalog/hetzner.json"))
        .expect("bundled hetzner catalog parses")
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

impl HetznerAdapter {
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

    /// Return the id of `spec.ssh_pubkey` already on the account, or upload it.
    async fn ensure_ssh_key(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        spec: &CreateSpec,
    ) -> Result<String, ProviderError> {
        // Hetzner paginates /ssh_keys at a maximum of 50 per page.
        let keys = self.get_json(http, token, "/ssh_keys?per_page=50").await?;
        if let Some(id) = find_ssh_key(&keys, &spec.ssh_pubkey) {
            return Ok(id);
        }
        let upload = json!({
            "name": format!("{SSH_KEY_PREFIX}-{}", spec.name),
            "public_key": spec.ssh_pubkey,
        });
        let url = http.url(API_BASE, "/ssh_keys");
        let response = http
            .post_json(&url, token, &upload)
            .send()
            .await
            .map_err(transport)?;
        let body = json_body(check(response, token).await?).await?;
        body.pointer("/ssh_key/id")
            .and_then(json_id)
            .ok_or_else(|| ProviderError::api(201, "ssh_key upload response missing id"))
    }
}

/// A JSON id as a string — accepts `123` or `"123"`.
fn json_id(value: &Value) -> Option<String> {
    value
        .as_u64()
        .map(|id| id.to_string())
        .or_else(|| value.as_str().map(str::to_owned))
}

/// One server type's pricing merged from `GET /pricing`.
#[derive(Debug, Clone, PartialEq)]
pub struct TypePricing {
    /// Lowest monthly price across locations, converted to USD.
    pub monthly_usd: f64,
    /// Location ids the type is priced in — its availability set.
    pub locations: Vec<String>,
    /// USD monthly price per location — Hetzner prices differ by
    /// location, so a provision approval must quote the region's own
    /// price, not the cheapest-location min.
    pub usd_by_location: BTreeMap<String, f64>,
}

/// `GET /pricing` body → per-server-type pricing keyed by name. Takes the
/// minimum `price_monthly.net` across locations (locations price slightly
/// differently; the min is the advertised list price). Types with no usable
/// price are omitted, so a name absent from the map is not purchasable.
pub fn parse_pricing(body: &Value) -> HashMap<String, TypePricing> {
    let mut out = HashMap::new();
    let Some(types) = body
        .pointer("/pricing/server_types")
        .and_then(Value::as_array)
    else {
        return out;
    };
    for entry in types {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        let mut monthly_eur = f64::INFINITY;
        let mut locations = Vec::new();
        let mut usd_by_location = BTreeMap::new();
        let prices = entry.get("prices").and_then(Value::as_array);
        for price in prices.into_iter().flatten() {
            let (Some(location), Some(net)) = (
                price.get("location").and_then(Value::as_str),
                price
                    .pointer("/price_monthly/net")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<f64>().ok()),
            ) else {
                continue;
            };
            monthly_eur = monthly_eur.min(net);
            locations.push(location.to_owned());
            usd_by_location.insert(location.to_owned(), net * EUR_USD);
        }
        if monthly_eur.is_finite() {
            out.insert(
                name.to_owned(),
                TypePricing {
                    monthly_usd: monthly_eur * EUR_USD,
                    locations,
                    usd_by_location,
                },
            );
        }
    }
    out
}

/// `GET /server_types` body merged with [`parse_pricing`] output → plans.
/// Deprecated types and types with no pricing row are dropped, and each
/// type's region list is its priced locations intersected with
/// `known_regions` so retired/unknown locations never leak into a plan.
pub fn parse_server_types(
    body: &Value,
    pricing: &HashMap<String, TypePricing>,
    known_regions: &[ProviderRegion],
) -> Vec<ProviderPlan> {
    let known: HashSet<&str> = known_regions.iter().map(|r| r.id.as_str()).collect();
    body.get("server_types")
        .and_then(Value::as_array)
        .map(|types| {
            types
                .iter()
                .filter(|t| {
                    !t.get("deprecated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
                .filter_map(|t| {
                    let name = t.get("name")?.as_str()?;
                    let price = pricing.get(name)?;
                    Some(ProviderPlan {
                        id: name.to_owned(),
                        name: plan_name(t, name),
                        vcpus: t.get("cores")?.as_u64()? as u32,
                        // Hetzner reports memory in GB; ProviderPlan is GiB.
                        ram_gb: t.get("memory")?.as_f64()? as f32,
                        disk_gb: t.get("disk")?.as_u64()? as u32,
                        price_monthly_usd: price.monthly_usd,
                        price_by_region: price
                            .usd_by_location
                            .iter()
                            .filter(|(l, _)| known.contains(l.as_str()))
                            .map(|(l, p)| (l.clone(), *p))
                            .collect(),
                        regions: price
                            .locations
                            .iter()
                            .filter(|l| known.contains(l.as_str()))
                            .cloned()
                            .collect(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn plan_name(server_type: &Value, name: &str) -> String {
    server_type
        .get("description")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty() && *d != name)
        .map(|d| format!("{d} {name}"))
        .unwrap_or_else(|| name.to_owned())
}

/// `GET /ssh_keys` body → the id of the key whose `public_key` matches
/// `public_key`, if one is already on the account.
pub fn find_ssh_key(body: &Value, public_key: &str) -> Option<String> {
    body.get("ssh_keys")?.as_array()?.iter().find_map(|key| {
        (key.get("public_key")?.as_str()? == public_key)
            .then(|| key.get("id").and_then(json_id))
            .flatten()
    })
}

/// `POST /servers` request body: key-only auth on Ubuntu 24.04.
pub fn create_request_body(spec: &CreateSpec, ssh_key_id: &str) -> Value {
    // Hetzner accepts key ids (numbers) or names (strings); emit a number
    // when the id is numeric so it is unambiguous.
    let key = ssh_key_id
        .parse::<u64>()
        .map_or_else(|_| json!(ssh_key_id), |id| json!(id));
    json!({
        "name": spec.name,
        "server_type": spec.plan_id,
        "location": spec.region,
        "image": UBUNTU_IMAGE,
        "ssh_keys": [key],
    })
}

/// `server.public_net.ipv4.ip`, when a public IPv4 is assigned.
fn public_ipv4(server: &Value) -> Option<String> {
    server
        .pointer("/public_net/ipv4/ip")?
        .as_str()
        .map(str::to_owned)
}

/// `POST /servers` response → [`CreatedServer`].
pub fn parse_server_created(body: &Value) -> Result<CreatedServer, ProviderError> {
    let server = body
        .get("server")
        .ok_or_else(|| ProviderError::api(201, "response missing server"))?;
    let server_id = server
        .get("id")
        .and_then(json_id)
        .ok_or_else(|| ProviderError::api(201, "server response missing id"))?;
    Ok(CreatedServer {
        server_id,
        ip: public_ipv4(server),
    })
}

/// `GET /servers/{id}` response → provisioning state. `running` with a
/// public IPv4 is `Active`; transitional states (`initializing`,
/// `starting`, `rebuilding`, `migrating`) are `Pending`; anything else is
/// a terminal `Failed` so `provider.wait` doesn't park forever on a server
/// that will never come up.
pub fn parse_server_status(body: &Value) -> ServerStatus {
    let Some(server) = body.get("server") else {
        return ServerStatus::Failed("response missing server".to_owned());
    };
    match server.get("status").and_then(Value::as_str).unwrap_or("") {
        "running" => match public_ipv4(server) {
            Some(ip) => ServerStatus::Active { ip },
            None => ServerStatus::Pending,
        },
        "initializing" | "starting" | "rebuilding" | "migrating" => ServerStatus::Pending,
        other => ServerStatus::Failed(format!("server status {other}")),
    }
}

#[async_trait]
impl ProviderAdapter for HetznerAdapter {
    fn id(&self) -> &'static str {
        "hetzner"
    }

    fn name(&self) -> &'static str {
        "Hetzner Cloud"
    }

    fn curated_plans(&self) -> Vec<ProviderPlan> {
        CATALOG.plans.clone()
    }

    fn regions(&self) -> Vec<ProviderRegion> {
        CATALOG.regions.clone()
    }

    async fn validate_token(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<(), ProviderError> {
        self.get_json(http, token, "/servers?per_page=1")
            .await
            .map(|_| ())
    }

    async fn fetch_plans(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<Vec<ProviderPlan>, ProviderError> {
        // /server_types paginates at 50/page — merge every page so the
        // synced catalog isn't truncated to the first page only.
        let mut items: Vec<Value> = Vec::new();
        let mut page = 1u64;
        for _ in 0..MAX_PAGES {
            let body = self
                .get_json(
                    http,
                    token,
                    &format!("/server_types?per_page=50&page={page}"),
                )
                .await?;
            if let Some(types) = body.get("server_types").and_then(Value::as_array) {
                items.extend(types.iter().cloned());
            }
            match body
                .pointer("/meta/pagination/next_page")
                .and_then(Value::as_u64)
            {
                Some(next) => page = next,
                None => break,
            }
        }
        let types = json!({ "server_types": items });
        let pricing = parse_pricing(&self.get_json(http, token, "/pricing").await?);
        Ok(parse_server_types(&types, &pricing, &self.regions()))
    }

    async fn create(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        spec: &CreateSpec,
    ) -> Result<CreatedServer, ProviderError> {
        let ssh_key_id = self.ensure_ssh_key(http, token, spec).await?;
        let url = http.url(API_BASE, "/servers");
        let body = create_request_body(spec, &ssh_key_id);
        let response = http
            .post_json(&url, token, &body)
            .send()
            .await
            .map_err(transport)?;
        parse_server_created(&json_body(check(response, token).await?).await?)
    }

    async fn status(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<ServerStatus, ProviderError> {
        let body = self
            .get_json(http, token, &format!("/servers/{server_id}"))
            .await?;
        Ok(parse_server_status(&body))
    }

    async fn delete(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<(), ProviderError> {
        let url = http.url(API_BASE, &format!("/servers/{server_id}"));
        let response = http.delete(&url, token).send().await.map_err(transport)?;
        check(response, token).await?;
        Ok(())
    }
}

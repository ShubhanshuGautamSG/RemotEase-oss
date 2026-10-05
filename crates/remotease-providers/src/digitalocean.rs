//! DigitalOcean adapter — `https://api.digitalocean.com/v2`.
//!
//! Every async trait method is a thin HTTP wrapper around a pure `parse_*`
//! function, so the response mapping is exercised by fixture tests with no
//! HTTP at all. Provider tokens only ever leave this module inside the
//! `Authorization: Bearer` header that [`HttpClient`] attaches.

use std::collections::HashSet;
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
const API_BASE: &str = "https://api.digitalocean.com/v2";

/// DO image slug for Ubuntu 24.04 LTS (x86_64).
const UBUNTU_IMAGE: &str = "ubuntu-24-04-x64";

/// `name` prefix on keys uploaded by [`DigitalOceanAdapter::ensure_ssh_key`]
/// so they're recognizable in the DO console.
const SSH_KEY_PREFIX: &str = "remotease";

/// Safety bound on pagination loops — a misbehaving API that never ends
/// its `next` links must not spin a sync forever.
const MAX_PAGES: u64 = 50;

/// The DigitalOcean adapter. Stateless — all state lives in call args.
pub struct DigitalOceanAdapter;

/// The bundled curated catalog (`catalog/digitalocean.json`), parsed once.
/// List prices as of 2026-10; live `provider.sync` rows supersede these when
/// a token is linked.
#[derive(Deserialize)]
struct Catalog {
    regions: Vec<ProviderRegion>,
    plans: Vec<ProviderPlan>,
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../catalog/digitalocean.json"))
        .expect("bundled digitalocean catalog parses")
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

impl DigitalOceanAdapter {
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
        let keys = self
            .get_json(http, token, "/account/keys?per_page=200")
            .await?;
        if let Some(id) = find_ssh_key(&keys, &spec.ssh_pubkey) {
            return Ok(id);
        }
        let upload = json!({
            "name": format!("{SSH_KEY_PREFIX}-{}", spec.name),
            "public_key": spec.ssh_pubkey,
        });
        let url = http.url(API_BASE, "/account/keys");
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

    /// Fetch every page of a DO list endpoint (`links.pages.next` chains)
    /// and merge the items under `key` into one array.
    async fn get_paginated(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        first_path: &str,
        key: &str,
    ) -> Result<Vec<Value>, ProviderError> {
        let mut items: Vec<Value> = Vec::new();
        let mut path = first_path.to_string();
        for _ in 0..MAX_PAGES {
            let body = self.get_json(http, token, &path).await?;
            if let Some(arr) = body.get(key).and_then(Value::as_array) {
                items.extend(arr.iter().cloned());
            }
            let Some(next) = body.pointer("/links/pages/next").and_then(Value::as_str) else {
                break;
            };
            // Only the path+query of the API-supplied URL is honored —
            // the request stays on our configured base (and its test
            // override) regardless of what host the link names.
            path = next
                .starts_with('/')
                .then(|| next.to_string())
                .or_else(|| next.splitn(4, '/').nth(3).map(|p| format!("/{p}")))
                .ok_or_else(|| ProviderError::api(200, "bad pagination link"))?;
        }
        Ok(items)
    }
}

/// A JSON id as a string — accepts `123` or `"123"`.
fn json_id(value: &Value) -> Option<String> {
    value
        .as_u64()
        .map(|id| id.to_string())
        .or_else(|| value.as_str().map(str::to_owned))
}

/// `GET /regions` body → region list; `available: false` regions dropped.
pub fn parse_regions(body: &Value) -> Vec<ProviderRegion> {
    body.get("regions")
        .and_then(Value::as_array)
        .map(|regions| {
            regions
                .iter()
                .filter(|r| r.get("available").and_then(Value::as_bool).unwrap_or(false))
                .filter_map(|r| {
                    Some(ProviderRegion {
                        id: r.get("slug")?.as_str()?.to_owned(),
                        name: r.get("name")?.as_str()?.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `GET /sizes` body → plans. Sizes with `available: false` are dropped, and
/// each size's region list is intersected with the live region ids so retired
/// regions never leak into a plan.
pub fn parse_sizes(body: &Value, regions: &[ProviderRegion]) -> Vec<ProviderPlan> {
    let known: HashSet<&str> = regions.iter().map(|r| r.id.as_str()).collect();
    body.get("sizes")
        .and_then(Value::as_array)
        .map(|sizes| {
            sizes
                .iter()
                .filter(|s| s.get("available").and_then(Value::as_bool).unwrap_or(false))
                .filter_map(|s| {
                    let slug = s.get("slug")?.as_str()?;
                    Some(ProviderPlan {
                        id: slug.to_owned(),
                        name: plan_name(s, slug),
                        vcpus: s.get("vcpus")?.as_u64()? as u32,
                        // DO reports memory in MiB; ProviderPlan is GiB.
                        ram_gb: s.get("memory")?.as_f64()? as f32 / 1024.0,
                        disk_gb: s.get("disk")?.as_u64()? as u32,
                        price_monthly_usd: s.get("price_monthly")?.as_f64()?,
                        price_by_region: std::collections::BTreeMap::new(),
                        regions: s
                            .get("regions")
                            .and_then(Value::as_array)
                            .map(|rs| {
                                rs.iter()
                                    .filter_map(Value::as_str)
                                    .filter(|r| known.contains(r))
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn plan_name(size: &Value, slug: &str) -> String {
    match size.get("description").and_then(Value::as_str) {
        Some(description) if !description.is_empty() => format!("{description} {slug}"),
        _ => slug.to_owned(),
    }
}

/// `GET /account/keys` body → the id of the key whose `public_key` matches
/// `public_key`, if one is already linked to the account.
pub fn find_ssh_key(body: &Value, public_key: &str) -> Option<String> {
    body.get("ssh_keys")?.as_array()?.iter().find_map(|key| {
        (key.get("public_key")?.as_str()? == public_key)
            .then(|| key.get("id").and_then(json_id))
            .flatten()
    })
}

/// `POST /droplets` request body: key-only auth on Ubuntu 24.04.
pub fn create_request_body(spec: &CreateSpec, ssh_key_id: &str) -> Value {
    // DO accepts key ids (numbers) or fingerprints (strings); emit a number
    // when the id is numeric so it is unambiguous.
    let key = ssh_key_id
        .parse::<u64>()
        .map_or_else(|_| json!(ssh_key_id), |id| json!(id));
    json!({
        "name": spec.name,
        "region": spec.region,
        "size": spec.plan_id,
        "image": UBUNTU_IMAGE,
        "ssh_keys": [key],
    })
}

/// First public IPv4 address on a `droplet` object, if assigned.
fn public_ipv4(droplet: &Value) -> Option<String> {
    droplet
        .pointer("/networks/v4")?
        .as_array()?
        .iter()
        .find_map(|net| {
            (net.get("type")?.as_str()? == "public")
                .then(|| net.get("ip_address")?.as_str())
                .flatten()
                .map(str::to_owned)
        })
}

/// `POST /droplets` response → [`CreatedServer`].
pub fn parse_droplet_created(body: &Value) -> Result<CreatedServer, ProviderError> {
    let droplet = body
        .get("droplet")
        .ok_or_else(|| ProviderError::api(200, "response missing droplet"))?;
    let server_id = droplet
        .get("id")
        .and_then(json_id)
        .ok_or_else(|| ProviderError::api(200, "droplet response missing id"))?;
    Ok(CreatedServer {
        server_id,
        ip: public_ipv4(droplet),
    })
}

/// `GET /droplets/{id}` response → provisioning state. `active` with a public
/// IPv4 is `Active`; `new`/`active`-without-IP is `Pending`; anything else is
/// a terminal `Failed` so `provider.wait` doesn't park forever on a droplet
/// that will never come up.
pub fn parse_droplet_status(body: &Value) -> ServerStatus {
    let Some(droplet) = body.get("droplet") else {
        return ServerStatus::Failed("response missing droplet".to_owned());
    };
    match droplet.get("status").and_then(Value::as_str).unwrap_or("") {
        "active" => match public_ipv4(droplet) {
            Some(ip) => ServerStatus::Active { ip },
            None => ServerStatus::Pending,
        },
        "new" | "in-progress" => ServerStatus::Pending,
        other => ServerStatus::Failed(format!("droplet status {other}")),
    }
}

#[async_trait]
impl ProviderAdapter for DigitalOceanAdapter {
    fn id(&self) -> &'static str {
        "digitalocean"
    }

    fn name(&self) -> &'static str {
        "DigitalOcean"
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
        self.get_json(http, token, "/account").await.map(|_| ())
    }

    async fn fetch_plans(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<Vec<ProviderPlan>, ProviderError> {
        let regions = parse_regions(&json!({
            "regions": self
                .get_paginated(http, token, "/regions?per_page=200", "regions")
                .await?
        }));
        let sizes = json!({
            "sizes": self
                .get_paginated(http, token, "/sizes?per_page=200", "sizes")
                .await?
        });
        Ok(parse_sizes(&sizes, &regions))
    }

    async fn create(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        spec: &CreateSpec,
    ) -> Result<CreatedServer, ProviderError> {
        let ssh_key_id = self.ensure_ssh_key(http, token, spec).await?;
        let url = http.url(API_BASE, "/droplets");
        let body = create_request_body(spec, &ssh_key_id);
        let response = http
            .post_json(&url, token, &body)
            .send()
            .await
            .map_err(transport)?;
        parse_droplet_created(&json_body(check(response, token).await?).await?)
    }

    async fn status(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<ServerStatus, ProviderError> {
        let body = self
            .get_json(http, token, &format!("/droplets/{server_id}"))
            .await?;
        Ok(parse_droplet_status(&body))
    }

    async fn delete(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<(), ProviderError> {
        let url = http.url(API_BASE, &format!("/droplets/{server_id}"));
        let response = http.delete(&url, token).send().await.map_err(transport)?;
        check(response, token).await?;
        Ok(())
    }
}

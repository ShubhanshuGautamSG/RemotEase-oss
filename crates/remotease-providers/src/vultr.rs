//! Vultr adapter — `https://api.vultr.com/v2`.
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
const API_BASE: &str = "https://api.vultr.com/v2";

/// `name` prefix on keys uploaded by [`VultrAdapter::ensure_ssh_key`] so
/// they're recognizable in the Vultr console.
const SSH_KEY_PREFIX: &str = "remotease";

/// Plan tiers surfaced in the marketplace: regular Cloud Compute (`vc2`),
/// High Frequency (`vhf`), and High Performance (`vhp`). Dedicated cloud,
/// GPU, and bare-metal rows are not cheap-VPS plans and are filtered out.
const CLOUD_TIERS: [&str; 3] = ["vc2", "vhf", "vhp"];

/// Safety bound on pagination loops — a misbehaving API that never ends
/// its `next` links must not spin a sync forever.
const MAX_PAGES: u64 = 50;

/// The Vultr adapter. Stateless — all state lives in call args.
pub struct VultrAdapter;

/// The bundled curated catalog (`catalog/vultr.json`), parsed once.
/// List prices as of 2026-10; live `provider.sync` rows supersede these when
/// a token is linked.
#[derive(Deserialize)]
struct Catalog {
    regions: Vec<ProviderRegion>,
    plans: Vec<ProviderPlan>,
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../catalog/vultr.json"))
        .expect("bundled vultr catalog parses")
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

impl VultrAdapter {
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
        // Vultr paginates /ssh-keys at a maximum of 100 per page.
        let keys = self.get_json(http, token, "/ssh-keys?per_page=100").await?;
        if let Some(id) = find_ssh_key(&keys, &spec.ssh_pubkey) {
            return Ok(id);
        }
        let upload = json!({
            "name": format!("{SSH_KEY_PREFIX}-{}", spec.name),
            "ssh_key": spec.ssh_pubkey,
        });
        let url = http.url(API_BASE, "/ssh-keys");
        let response = http
            .post_json(&url, token, &upload)
            .send()
            .await
            .map_err(transport)?;
        let body = json_body(check(response, token).await?).await?;
        body.pointer("/ssh_key/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| ProviderError::api(200, "ssh_key upload response missing id"))
    }

    /// The Vultr `os_id` for Ubuntu 24.04 LTS x64, looked up live from `/os`.
    async fn ubuntu_os_id(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<u64, ProviderError> {
        let os = self.get_json(http, token, "/os?per_page=100").await?;
        find_ubuntu_os_id(&os)
            .ok_or_else(|| ProviderError::api(200, "no Ubuntu 24.04 LTS x64 image in /os"))
    }
}

/// `GET /plans` body → plans. Only the standard cloud tiers (`vc2`, `vhf`,
/// `vhp`) are surfaced — GPU, dedicated, and bare-metal rows are dropped —
/// and each plan's `locations` are intersected with `known_regions` so
/// retired/unknown regions never leak into a plan.
pub fn parse_plans(body: &Value, known_regions: &[ProviderRegion]) -> Vec<ProviderPlan> {
    let known: HashSet<&str> = known_regions.iter().map(|r| r.id.as_str()).collect();
    body.get("plans")
        .and_then(Value::as_array)
        .map(|plans| {
            plans
                .iter()
                .filter(|p| {
                    p.get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|t| CLOUD_TIERS.contains(&t))
                })
                .filter_map(|p| {
                    let id = p.get("id")?.as_str()?;
                    let price = p.get("monthly_cost")?.as_f64()?;
                    if price <= 0.0 {
                        return None;
                    }
                    let vcpus = p.get("vcpu_count")?.as_u64()? as u32;
                    // Vultr reports ram in MiB; ProviderPlan is GiB.
                    let ram_gb = p.get("ram")?.as_f64()? as f32 / 1024.0;
                    let disk_gb = p.get("disk")?.as_u64()? as u32;
                    Some(ProviderPlan {
                        id: id.to_owned(),
                        name: plan_name(p, vcpus, ram_gb, disk_gb),
                        vcpus,
                        ram_gb,
                        disk_gb,
                        price_monthly_usd: price,
                        price_by_region: std::collections::BTreeMap::new(),
                        regions: p
                            .get("locations")
                            .and_then(Value::as_array)
                            .map(|ls| {
                                ls.iter()
                                    .filter_map(Value::as_str)
                                    .filter(|l| known.contains(l))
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

/// Display name for a Vultr plan, e.g. `Cloud Compute 2 vCPU · 4 GiB · 80 GB`.
fn plan_name(plan: &Value, vcpus: u32, ram_gb: f32, disk_gb: u32) -> String {
    let tier = match plan.get("type").and_then(Value::as_str).unwrap_or("") {
        "vhf" => "High Frequency",
        "vhp" => "High Performance",
        _ => "Cloud Compute",
    };
    format!("{tier} {vcpus} vCPU · {ram_gb} GiB · {disk_gb} GB")
}

/// Percent-encode a cursor token for a query value — Vultr cursors are
/// opaque; only unreserved chars go through raw.
fn encode_query_value(v: &str) -> String {
    let mut out = String::new();
    for &b in v.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `GET /os` body → the `os_id` of Ubuntu 24.04 LTS x64.
pub fn find_ubuntu_os_id(body: &Value) -> Option<u64> {
    body.get("os")?.as_array()?.iter().find_map(|os| {
        let name = os.get("name")?.as_str()?;
        let family = os.get("family").and_then(Value::as_str).unwrap_or("");
        let arch = os.get("arch").and_then(Value::as_str).unwrap_or("");
        (family == "ubuntu" && arch == "x64" && name.contains("24.04"))
            .then(|| os.get("id").and_then(Value::as_u64))
            .flatten()
    })
}

/// `GET /ssh-keys` body → the id of the key whose `ssh_key` matches
/// `public_key`, if one is already on the account.
pub fn find_ssh_key(body: &Value, public_key: &str) -> Option<String> {
    body.get("ssh_keys")?.as_array()?.iter().find_map(|key| {
        (key.get("ssh_key")?.as_str()? == public_key)
            .then(|| key.get("id").and_then(Value::as_str))
            .flatten()
            .map(str::to_owned)
    })
}

/// `POST /instances` request body: key-only auth on Ubuntu 24.04 LTS x64.
pub fn create_request_body(spec: &CreateSpec, ssh_key_id: &str, os_id: u64) -> Value {
    json!({
        "region": spec.region,
        "plan": spec.plan_id,
        "label": spec.name,
        "os_id": os_id,
        "sshkey_id": [ssh_key_id],
    })
}

/// `instance.main_ip`, when it is a real assigned address — Vultr reports
/// `"0.0.0.0"` while an instance is still provisioning.
fn main_ip(instance: &Value) -> Option<String> {
    instance
        .get("main_ip")?
        .as_str()
        .filter(|ip| !ip.is_empty() && *ip != "0.0.0.0")
        .map(str::to_owned)
}

/// `POST /instances` response → [`CreatedServer`].
pub fn parse_instance_created(body: &Value) -> Result<CreatedServer, ProviderError> {
    let instance = body
        .get("instance")
        .ok_or_else(|| ProviderError::api(200, "response missing instance"))?;
    let server_id = instance
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ProviderError::api(200, "instance response missing id"))?;
    Ok(CreatedServer {
        server_id,
        ip: main_ip(instance),
    })
}

/// `GET /instances/{id}` response → provisioning state. `active` with a real
/// `main_ip` is `Active`; `pending` (or `active` still on `0.0.0.0`) is
/// `Pending`; anything else is a terminal `Failed` so `provider.wait` doesn't
/// park forever on an instance that will never come up.
pub fn parse_instance_status(body: &Value) -> ServerStatus {
    let Some(instance) = body.get("instance") else {
        return ServerStatus::Failed("response missing instance".to_owned());
    };
    match instance.get("status").and_then(Value::as_str).unwrap_or("") {
        "active" => match main_ip(instance) {
            Some(ip) => ServerStatus::Active { ip },
            None => ServerStatus::Pending,
        },
        "pending" => ServerStatus::Pending,
        other => ServerStatus::Failed(format!("instance status {other}")),
    }
}

#[async_trait]
impl ProviderAdapter for VultrAdapter {
    fn id(&self) -> &'static str {
        "vultr"
    }

    fn name(&self) -> &'static str {
        "Vultr"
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
        // /plans paginates via a `meta.links.next` cursor — merge every
        // page so the synced catalog isn't truncated to page one only.
        let mut items: Vec<Value> = Vec::new();
        let mut path = "/plans?per_page=100".to_string();
        for _ in 0..MAX_PAGES {
            let page = self.get_json(http, token, &path).await?;
            if let Some(plans) = page.get("plans").and_then(Value::as_array) {
                items.extend(plans.iter().cloned());
            }
            let next = page
                .pointer("/meta/links/next")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if next.is_empty() {
                break;
            }
            path = format!("/plans?per_page=100&cursor={}", encode_query_value(next));
        }
        let merged = json!({ "plans": items });
        Ok(parse_plans(&merged, &self.regions()))
    }

    async fn create(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        spec: &CreateSpec,
    ) -> Result<CreatedServer, ProviderError> {
        let ssh_key_id = self.ensure_ssh_key(http, token, spec).await?;
        let os_id = self.ubuntu_os_id(http, token).await?;
        let url = http.url(API_BASE, "/instances");
        let body = create_request_body(spec, &ssh_key_id, os_id);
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
            .get_json(http, token, &format!("/instances/{server_id}"))
            .await?;
        Ok(parse_instance_status(&body))
    }

    async fn delete(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<(), ProviderError> {
        let url = http.url(API_BASE, &format!("/instances/{server_id}"));
        let response = http.delete(&url, token).send().await.map_err(transport)?;
        check(response, token).await?;
        Ok(())
    }
}

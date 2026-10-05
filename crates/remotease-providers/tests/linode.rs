//! Linode adapter tests.
//!
//! Fixture-driven per the M3/M8 pattern: pure `parse_*` functions are
//! exercised against recorded API responses under `tests/fixtures/`, and
//! the async calls are exercised against a local HTTP/1.1 stub bound to
//! 127.0.0.1 via `HttpClient::with_base_url`. No test here ever reaches
//! api.linode.com.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use remotease_providers::linode;
use remotease_providers::{
    CreateSpec, HttpClient, LinkedToken, LinodeAdapter, ProviderAdapter, ProviderError,
    ServerStatus,
};
use serde_json::{Value, json};

const TYPES_FIXTURE: &str = include_str!("fixtures/linode_types.json");
const REGIONS_FIXTURE: &str = include_str!("fixtures/linode_regions.json");

const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRemoteaseTestKey00 dev@box";

fn token() -> LinkedToken {
    LinkedToken::new("linode_testtoken")
}

fn spec() -> CreateSpec {
    CreateSpec {
        plan_id: "g6-standard-2".to_owned(),
        region: "us-east".to_owned(),
        name: "web-1".to_owned(),
        ssh_pubkey: PUBKEY.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Curated catalog (offline baseline)
// ---------------------------------------------------------------------------

#[test]
fn curated_catalog_lists_real_plans() {
    let adapter = LinodeAdapter;
    let plans = adapter.curated_plans();
    assert_eq!(plans.len(), 10, "curated shared-CPU Linode plans");

    let cheapest = plans
        .iter()
        .min_by(|a, b| a.price_monthly_usd.total_cmp(&b.price_monthly_usd))
        .unwrap();
    assert_eq!(cheapest.id, "g6-nanode-1");
    assert_eq!(cheapest.price_monthly_usd, 5.0);

    let plan = plans.iter().find(|p| p.id == "g6-standard-2").unwrap();
    assert_eq!(plan.vcpus, 2);
    assert_eq!(plan.ram_gb, 4.0);
    assert_eq!(plan.disk_gb, 80);
    assert_eq!(plan.price_monthly_usd, 24.0);

    assert!(
        plans
            .iter()
            .all(|p| p.price_monthly_usd > 0.0 && !p.regions.is_empty()),
        "every curated plan has a price and regions"
    );
    let mut ids: Vec<&str> = plans.iter().map(|p| p.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), plans.len(), "plan ids must be unique");

    // Every plan region resolves against the adapter's region list.
    let regions = adapter.regions();
    assert!(regions.iter().any(|r| r.id == "us-east"));
    for plan in &plans {
        for region in &plan.regions {
            assert!(
                regions.iter().any(|r| &r.id == region),
                "plan {} lists unknown region {region}",
                plan.id
            );
        }
    }
}

#[test]
fn curated_catalog_carries_a_verified_at_stamp() {
    // The bundled catalog states when its prices were last verified —
    // `provider.plans` surfaces it as `catalog_verified_at`.
    assert!(LinodeAdapter.catalog_verified_at().is_some());
}

// ---------------------------------------------------------------------------
// Pure parse fns over recorded fixtures
// ---------------------------------------------------------------------------

#[test]
fn parse_types_maps_fixture_and_filters() {
    let body: Value = serde_json::from_str(TYPES_FIXTURE).unwrap();
    let plans = linode::parse_types(&body, &LinodeAdapter.regions());

    // 6 rows in the fixture: a dedicated, a gpu, and a priceless legacy
    // tier are not shared-CPU plans — all three are dropped.
    assert_eq!(plans.len(), 3);
    assert!(!plans.iter().any(|p| p.id == "g6-dedicated-4"));
    assert!(!plans.iter().any(|p| p.id == "g7-gpu-1"));
    assert!(!plans.iter().any(|p| p.id == "g6-nanode-0"));

    let plan = plans.iter().find(|p| p.id == "g6-standard-2").unwrap();
    assert_eq!(plan.name, "Linode 4GB");
    assert_eq!(plan.vcpus, 2);
    assert_eq!(plan.ram_gb, 4.0);
    assert_eq!(plan.disk_gb, 80);
    assert_eq!(plan.price_monthly_usd, 24.0);
    // Shared plans deploy in every known region.
    assert!(plan.regions.iter().any(|r| r == "us-east"));

    // Region-priced overrides map to price_by_region, and unknown region
    // ids are dropped — a fixture row prices "zz-edge" which is not a
    // known core region.
    let nanode = plans.iter().find(|p| p.id == "g6-nanode-1").unwrap();
    assert_eq!(nanode.price_by_region.get("id-cgk"), Some(&6.0));
    assert_eq!(nanode.price_by_region.get("in-maa"), Some(&6.0));
    assert!(!nanode.price_by_region.contains_key("zz-edge"));

    let malformed = linode::parse_types(&json!({"data": "nope"}), &LinodeAdapter.regions());
    assert!(malformed.is_empty());
}

#[test]
fn parse_regions_keeps_only_linode_capable_sites() {
    let body: Value = serde_json::from_str(REGIONS_FIXTURE).unwrap();
    let regions = linode::parse_regions(&body);
    let ids: Vec<&str> = regions.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids.len(), 5);
    assert!(ids.contains(&"us-east"));
    // The edge site has no "Linodes" capability — it cannot host a VPS
    // and must not appear in the region picker.
    assert!(!ids.contains(&"ge-doh-1"));

    let frankfurt = regions.iter().find(|r| r.id == "eu-central").unwrap();
    assert_eq!(frankfurt.name, "Frankfurt, DE");
}

#[test]
fn create_request_body_matches_instance_shape() {
    let body = linode::create_request_body(&spec(), "thrown-away-root-pass");
    assert_eq!(
        body,
        json!({
            "region": "us-east",
            "type": "g6-standard-2",
            "label": "web-1",
            "image": "linode/ubuntu24.04",
            "authorized_keys": [PUBKEY],
            "root_pass": "thrown-away-root-pass",
            "backups_enabled": false,
        })
    );
}

#[test]
fn generated_root_pass_is_long_and_not_a_static_value() {
    let a = linode::generate_root_pass();
    let b = linode::generate_root_pass();
    assert!(a.len() >= 32, "root_pass must clear Linode's minimum");
    assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
    assert_ne!(a, b, "the throwaway password must be random per call");
}

#[test]
fn parse_created_returns_server_id_and_first_ip() {
    let body = json!({"id": 123456, "label": "web-1", "region": "us-east",
        "status": "provisioning", "ipv4": []});
    let created = linode::parse_instance_created(&body).unwrap();
    assert_eq!(created.server_id, "123456");
    assert_eq!(created.ip, None);

    let with_ip = json!({"id": 123457, "status": "running",
        "ipv4": ["203.0.113.7", "10.0.0.2"]});
    let created = linode::parse_instance_created(&with_ip).unwrap();
    assert_eq!(created.server_id, "123457");
    assert_eq!(created.ip.as_deref(), Some("203.0.113.7"));

    let missing = linode::parse_instance_created(&json!({"unexpected": true}));
    assert!(missing.is_err());
}

#[test]
fn parse_status_maps_linode_states() {
    let running = json!({"id": 1, "status": "running", "ipv4": ["203.0.113.7"]});
    match linode::parse_instance_status(&running) {
        ServerStatus::Active { ip } => assert_eq!(ip, "203.0.113.7"),
        other => panic!("expected Active, got {other:?}"),
    }

    // Running but no public IPv4 yet — still provisioning.
    let no_ip = json!({"id": 1, "status": "running", "ipv4": []});
    assert_eq!(linode::parse_instance_status(&no_ip), ServerStatus::Pending);

    for transitional in ["provisioning", "booting", "rebuilding", "migrating"] {
        let body = json!({"id": 1, "status": transitional, "ipv4": []});
        assert_eq!(
            linode::parse_instance_status(&body),
            ServerStatus::Pending,
            "{transitional} must be Pending"
        );
    }

    for terminal in ["deleting", "offline", "stopped"] {
        let body = json!({"id": 1, "status": terminal, "ipv4": []});
        assert!(
            matches!(
                linode::parse_instance_status(&body),
                ServerStatus::Failed(_)
            ),
            "{terminal} must be a terminal failure"
        );
    }
}

// ---------------------------------------------------------------------------
// Async calls against a local HTTP stub (no external network, no httpmock)
// ---------------------------------------------------------------------------

struct Route {
    method: &'static str,
    path: &'static str,
    status: u16,
    body: &'static str,
}

fn route(method: &'static str, path: &'static str, status: u16, body: &'static str) -> Route {
    Route {
        method,
        path,
        status,
        body,
    }
}

/// A minimal HTTP/1.1 stub: one std thread accepts connections sequentially,
/// matches `METHOD PATH` against the route table, records every request, and
/// replies with the canned status + JSON body. Requests matching no route get
/// a 500 — an unscripted call is a loud failure, not a silent default.
struct Stub {
    base: String,
    requests: Arc<Mutex<Vec<(String, String, String)>>>,
}

impl Stub {
    fn requests(&self) -> Vec<(String, String, String)> {
        self.requests.lock().unwrap().clone()
    }
}

fn stub(routes: Vec<Route>) -> Stub {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let Some((method, path, body)) = read_request(&mut stream) else {
                continue;
            };
            recorded
                .lock()
                .unwrap()
                .push((method.clone(), path.clone(), body));
            let (status, body) = routes
                .iter()
                .find(|r| r.method == method && r.path == path)
                .map(|r| (r.status, r.body))
                .unwrap_or((500, r#"{"error":"unscripted request"}"#));
            let reason = match status {
                200 => "OK",
                201 => "Created",
                202 => "Accepted",
                204 => "No Content",
                400 => "Bad Request",
                401 => "Unauthorized",
                404 => "Not Found",
                429 => "Too Many Requests",
                _ => "Internal Server Error",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            if stream.write_all(response.as_bytes()).is_err() {
                continue;
            }
        }
    });
    Stub {
        base: format!("http://127.0.0.1:{port}"),
        requests,
    }
}

/// Read one HTTP request: request line, headers, then exactly
/// Content-Length bytes of body.
fn read_request(stream: &mut std::net::TcpStream) -> Option<(String, String, String)> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut content_length = 0usize;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).ok()?;
    Some((method, path, String::from_utf8_lossy(&body).to_string()))
}

#[tokio::test]
async fn validate_token_succeeds_on_200() {
    let stub = stub(vec![route(
        "GET",
        "/profile",
        200,
        r#"{"uid": 1234, "username": "dev", "email": "dev@box", "restricted": false}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    LinodeAdapter.validate_token(&http, &token()).await.unwrap();
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "GET");
    assert_eq!(requests[0].1, "/profile");
}

#[tokio::test]
async fn validate_token_maps_401_to_unauthorized() {
    let stub = stub(vec![route(
        "GET",
        "/profile",
        401,
        r#"{"errors": [{"reason": "Invalid Token"}]}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let err = LinodeAdapter
        .validate_token(&http, &token())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Unauthorized), "{err}");
}

#[tokio::test]
async fn fetch_plans_follows_page_param() {
    // Page 1 reports `pages: 2`, so the adapter must request page 2 and
    // merge both pages into the catalog.
    let stub = stub(vec![
        route(
            "GET",
            "/linode/types?page_size=500&page=1",
            200,
            r#"{"data":[{"id":"g6-nanode-1","label":"Nanode 1GB","class":"nanode","disk":25600,"memory":1024,"vcpus":1,"price":{"hourly":0.0075,"monthly":5.0},"region_prices":[]}],"page":1,"pages":2,"results":2}"#,
        ),
        route(
            "GET",
            "/linode/types?page_size=500&page=2",
            200,
            r#"{"data":[{"id":"g6-standard-1","label":"Linode 2GB","class":"standard","disk":51200,"memory":2048,"vcpus":1,"price":{"hourly":0.018,"monthly":12.0},"region_prices":[]}],"page":2,"pages":2,"results":2}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let plans = LinodeAdapter.fetch_plans(&http, &token()).await.unwrap();
    assert_eq!(plans.len(), 2);
    assert!(plans.iter().any(|p| p.id == "g6-nanode-1"));
    assert!(plans.iter().any(|p| p.id == "g6-standard-1"));

    let requests = stub.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].1, "/linode/types?page_size=500&page=2");
}

#[tokio::test]
async fn create_posts_instance_with_authorized_key() {
    let stub = stub(vec![route(
        "POST",
        "/linode/instances",
        200,
        r#"{"id": 123456, "label": "web-1", "region": "us-east", "status": "provisioning", "ipv4": []}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let created = LinodeAdapter
        .create(&http, &token(), &spec())
        .await
        .unwrap();
    assert_eq!(created.server_id, "123456");
    assert_eq!(created.ip, None);

    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "one POST, no key-upload calls");
    let body: Value = serde_json::from_str(&requests[0].2).unwrap();
    assert_eq!(body["region"], "us-east");
    assert_eq!(body["type"], "g6-standard-2");
    assert_eq!(body["label"], "web-1");
    assert_eq!(body["image"], "linode/ubuntu24.04");
    assert_eq!(body["authorized_keys"], json!([PUBKEY]));
    // Linode requires a root_pass on image deploys — generated, used for
    // this call only, never stored or returned.
    let root_pass = body["root_pass"].as_str().expect("root_pass present");
    assert!(root_pass.len() >= 32);
}

#[tokio::test]
async fn create_surfaces_provider_error() {
    let stub = stub(vec![route(
        "POST",
        "/linode/instances",
        400,
        r#"{"errors": [{"field": "type", "reason": "A valid plan type by that ID was not found"}]}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let err = LinodeAdapter
        .create(&http, &token(), &spec())
        .await
        .unwrap_err();
    assert!(
        matches!(err, ProviderError::Api { status: 400, .. }),
        "{err}"
    );
}

#[tokio::test]
async fn status_and_delete_map_responses() {
    let stub = stub(vec![
        route(
            "GET",
            "/linode/instances/123456",
            200,
            r#"{"id": 123456, "status": "running", "ipv4": ["203.0.113.7"]}"#,
        ),
        route("DELETE", "/linode/instances/123456", 200, "{}"),
        route(
            "DELETE",
            "/linode/instances/999999",
            404,
            r#"{"errors": [{"reason": "Not found"}]}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);

    match LinodeAdapter
        .status(&http, &token(), "123456")
        .await
        .unwrap()
    {
        ServerStatus::Active { ip } => assert_eq!(ip, "203.0.113.7"),
        other => panic!("expected Active, got {other:?}"),
    }

    LinodeAdapter
        .delete(&http, &token(), "123456")
        .await
        .unwrap();

    let err = LinodeAdapter
        .delete(&http, &token(), "999999")
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::NotFound), "{err}");
}

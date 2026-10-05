//! DigitalOcean adapter tests.
//!
//! Fixture-driven per the M3 plan: pure `parse_*` functions are exercised
//! against recorded API responses under `tests/fixtures/`, and the async
//! calls are exercised against a local HTTP/1.1 stub bound to 127.0.0.1 via
//! `HttpClient::with_base_url`. No test here ever reaches
//! api.digitalocean.com.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use remotease_providers::digitalocean;
use remotease_providers::{
    CreateSpec, DigitalOceanAdapter, HttpClient, LinkedToken, ProviderAdapter, ProviderError,
    ServerStatus,
};
use serde_json::{Value, json};

const SIZES_FIXTURE: &str = include_str!("fixtures/do_sizes.json");
const DROPLET_FIXTURE: &str = include_str!("fixtures/do_droplet.json");

const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRemoteaseTestKey00 dev@box";

fn token() -> LinkedToken {
    LinkedToken::new("dop_v1_testtoken")
}

fn spec() -> CreateSpec {
    CreateSpec {
        plan_id: "s-1vcpu-1gb".to_owned(),
        region: "fra1".to_owned(),
        name: "web-1".to_owned(),
        ssh_pubkey: PUBKEY.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Curated catalog (offline baseline)
// ---------------------------------------------------------------------------

#[test]
fn curated_catalog_lists_real_plans() {
    let adapter = DigitalOceanAdapter;
    let plans = adapter.curated_plans();
    assert_eq!(plans.len(), 15, "~15 curated DO plans");

    let cheapest = plans
        .iter()
        .min_by(|a, b| a.price_monthly_usd.total_cmp(&b.price_monthly_usd))
        .unwrap();
    assert_eq!(cheapest.id, "s-1vcpu-512mb-10gb");
    assert_eq!(cheapest.price_monthly_usd, 4.0);

    let plan = plans.iter().find(|p| p.id == "s-1vcpu-1gb").unwrap();
    assert_eq!(plan.vcpus, 1);
    assert_eq!(plan.ram_gb, 1.0);
    assert_eq!(plan.disk_gb, 25);
    assert_eq!(plan.price_monthly_usd, 6.0);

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
    assert!(regions.iter().any(|r| r.id == "fra1"));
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

// ---------------------------------------------------------------------------
// Pure parse fns over recorded fixtures
// ---------------------------------------------------------------------------

/// A `GET /regions` body where `sfo1` is retired (`available: false`).
fn regions_body() -> Value {
    json!({
        "regions": [
            {"slug": "nyc1", "name": "New York 1", "available": true},
            {"slug": "nyc3", "name": "New York 3", "available": true},
            {"slug": "sfo3", "name": "San Francisco 3", "available": true},
            {"slug": "ams3", "name": "Amsterdam 3", "available": true},
            {"slug": "sgp1", "name": "Singapore 1", "available": true},
            {"slug": "lon1", "name": "London 1", "available": true},
            {"slug": "fra1", "name": "Frankfurt 1", "available": true},
            {"slug": "tor1", "name": "Toronto 1", "available": true},
            {"slug": "blr1", "name": "Bangalore 1", "available": true},
            {"slug": "syd1", "name": "Sydney 1", "available": true},
            {"slug": "sfo1", "name": "San Francisco 1", "available": false}
        ]
    })
}

#[test]
fn parse_regions_filters_unavailable() {
    let regions = digitalocean::parse_regions(&regions_body());
    assert_eq!(regions.len(), 10);
    assert!(
        regions
            .iter()
            .any(|r| r.id == "fra1" && r.name == "Frankfurt 1")
    );
    assert!(!regions.iter().any(|r| r.id == "sfo1"));
}

#[test]
fn parse_sizes_maps_fixture_and_filters() {
    let body: Value = serde_json::from_str(SIZES_FIXTURE).unwrap();
    let regions = digitalocean::parse_regions(&regions_body());
    let plans = digitalocean::parse_sizes(&body, &regions);

    // 4 sizes in the fixture, one with available:false.
    assert_eq!(plans.len(), 3);
    assert!(!plans.iter().any(|p| p.id == "s-1vcpu-2gb-intel"));

    let plan = plans.iter().find(|p| p.id == "s-1vcpu-1gb").unwrap();
    assert_eq!(plan.vcpus, 1);
    assert_eq!(plan.ram_gb, 1.0);
    assert_eq!(plan.disk_gb, 25);
    assert_eq!(plan.price_monthly_usd, 6.0);
    // The retired sfo1 region is merged out by /regions.
    assert!(!plan.regions.iter().any(|r| r == "sfo1"));
    assert!(plan.regions.iter().any(|r| r == "fra1"));
    assert_eq!(plan.regions.len(), 10);

    let amd = plans.iter().find(|p| p.id == "s-8vcpu-16gb-amd").unwrap();
    assert_eq!(amd.ram_gb, 16.0);
    assert_eq!(amd.price_monthly_usd, 112.0);
}

#[test]
fn create_request_body_matches_droplet_shape() {
    let body = digitalocean::create_request_body(&spec(), "42");
    assert_eq!(
        body,
        json!({
            "name": "web-1",
            "region": "fra1",
            "size": "s-1vcpu-1gb",
            "image": "ubuntu-24-04-x64",
            "ssh_keys": [42]
        })
    );
}

#[test]
fn find_ssh_key_matches_by_public_key() {
    let body = json!({
        "ssh_keys": [
            {"id": 7, "name": "laptop", "public_key": "ssh-ed25519 OTHERKEY user@x", "fingerprint": "aa"},
            {"id": 9, "name": "remotease", "public_key": PUBKEY, "fingerprint": "bb"}
        ]
    });
    assert_eq!(
        digitalocean::find_ssh_key(&body, PUBKEY).as_deref(),
        Some("9")
    );
    assert!(digitalocean::find_ssh_key(&body, "ssh-ed25519 NOMATCH").is_none());
}

#[test]
fn parse_status_active_only_with_public_ipv4() {
    let body: Value = serde_json::from_str(DROPLET_FIXTURE).unwrap();
    match digitalocean::parse_droplet_status(&body) {
        ServerStatus::Active { ip } => assert_eq!(ip, "104.236.32.182"),
        other => panic!("expected Active, got {other:?}"),
    }

    let building = json!({"droplet": {"id": 1, "status": "new", "networks": {"v4": []}}});
    assert_eq!(
        digitalocean::parse_droplet_status(&building),
        ServerStatus::Pending
    );

    // Active status but only a private IP — still provisioning.
    let no_public = json!({"droplet": {"id": 1, "status": "active",
        "networks": {"v4": [{"type": "private", "ip_address": "10.0.0.1"}]}}});
    assert_eq!(
        digitalocean::parse_droplet_status(&no_public),
        ServerStatus::Pending
    );

    let archived = json!({"droplet": {"id": 1, "status": "archive", "networks": {"v4": []}}});
    assert!(matches!(
        digitalocean::parse_droplet_status(&archived),
        ServerStatus::Failed(_)
    ));
}

#[test]
fn parse_created_returns_server_id_and_ip() {
    let body: Value = serde_json::from_str(DROPLET_FIXTURE).unwrap();
    let created = digitalocean::parse_droplet_created(&body).unwrap();
    assert_eq!(created.server_id, "3164444");
    assert_eq!(created.ip.as_deref(), Some("104.236.32.182"));

    let pending = json!({"droplet": {"id": 555, "status": "new", "networks": {"v4": []}}});
    let created = digitalocean::parse_droplet_created(&pending).unwrap();
    assert_eq!(created.server_id, "555");
    assert_eq!(created.ip, None);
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
                .unwrap_or((500, r#"{"message":"unscripted request"}"#));
            let reason = match status {
                200 => "OK",
                201 => "Created",
                202 => "Accepted",
                204 => "No Content",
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
        "/account",
        200,
        r#"{"account":{"email":"dev@example.com","droplet_limit":25}}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    DigitalOceanAdapter
        .validate_token(&http, &token())
        .await
        .unwrap();
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "GET");
    assert_eq!(requests[0].1, "/account");
}

#[tokio::test]
async fn validate_token_maps_401_to_unauthorized() {
    let stub = stub(vec![route(
        "GET",
        "/account",
        401,
        r#"{"message":"bad token"}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let err = DigitalOceanAdapter
        .validate_token(&http, &token())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Unauthorized), "{err}");
}

#[tokio::test]
async fn fetch_plans_merges_sizes_and_regions() {
    let stub = stub(vec![
        route(
            "GET",
            "/regions?per_page=200",
            200,
            r#"{"regions":[
                {"slug":"nyc1","name":"New York 1","available":true},
                {"slug":"nyc3","name":"New York 3","available":true},
                {"slug":"sfo3","name":"San Francisco 3","available":true},
                {"slug":"ams3","name":"Amsterdam 3","available":true},
                {"slug":"sgp1","name":"Singapore 1","available":true},
                {"slug":"lon1","name":"London 1","available":true},
                {"slug":"fra1","name":"Frankfurt 1","available":true},
                {"slug":"tor1","name":"Toronto 1","available":true},
                {"slug":"blr1","name":"Bangalore 1","available":true},
                {"slug":"syd1","name":"Sydney 1","available":true},
                {"slug":"sfo1","name":"San Francisco 1","available":false}
            ]}"#,
        ),
        route("GET", "/sizes?per_page=200", 200, SIZES_FIXTURE),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let plans = DigitalOceanAdapter
        .fetch_plans(&http, &token())
        .await
        .unwrap();
    assert_eq!(plans.len(), 3);
    let plan = plans.iter().find(|p| p.id == "s-1vcpu-1gb").unwrap();
    assert!(!plan.regions.iter().any(|r| r == "sfo1"));
    assert!(plan.regions.iter().any(|r| r == "fra1"));
}

#[tokio::test]
async fn create_uploads_missing_key_then_creates_droplet() {
    let stub = stub(vec![
        route(
            "GET",
            "/account/keys?per_page=200",
            200,
            r#"{"ssh_keys":[{"id":7,"name":"laptop","public_key":"ssh-ed25519 OTHER user@x"}]}"#,
        ),
        route(
            "POST",
            "/account/keys",
            201,
            r#"{"ssh_key":{"id":9,"name":"remotease-web-1","public_key":"uploaded"}}"#,
        ),
        route(
            "POST",
            "/droplets",
            202,
            r#"{"droplet":{"id":555,"name":"web-1","status":"new","networks":{"v4":[]}}}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let created = DigitalOceanAdapter
        .create(&http, &token(), &spec())
        .await
        .unwrap();
    assert_eq!(created.server_id, "555");
    assert_eq!(created.ip, None);

    let requests = stub.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].0, "GET");
    assert_eq!(requests[0].1, "/account/keys?per_page=200");
    assert_eq!(requests[1].0, "POST");
    assert_eq!(requests[1].1, "/account/keys");
    let upload: Value = serde_json::from_str(&requests[1].2).unwrap();
    assert_eq!(upload["public_key"], PUBKEY);
    let droplet: Value = serde_json::from_str(&requests[2].2).unwrap();
    assert_eq!(droplet["image"], "ubuntu-24-04-x64");
    assert_eq!(droplet["size"], "s-1vcpu-1gb");
    assert_eq!(droplet["region"], "fra1");
    assert_eq!(droplet["ssh_keys"], json!([9]));
}

#[tokio::test]
async fn create_reuses_existing_key() {
    let stub = stub(vec![
        route(
            "GET",
            "/account/keys?per_page=200",
            200,
            "{\"ssh_keys\":[{\"id\":42,\"name\":\"remotease-web-1\",\"public_key\":\"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRemoteaseTestKey00 dev@box\"}]}",
        ),
        route(
            "POST",
            "/droplets",
            202,
            r#"{"droplet":{"id":556,"name":"web-1","status":"new","networks":{"v4":[]}}}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let created = DigitalOceanAdapter
        .create(&http, &token(), &spec())
        .await
        .unwrap();
    assert_eq!(created.server_id, "556");

    // Key already present → no upload call.
    let requests = stub.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].1, "/account/keys?per_page=200");
    let droplet: Value = serde_json::from_str(&requests[1].2).unwrap();
    assert_eq!(droplet["ssh_keys"], json!([42]));
}

#[tokio::test]
async fn status_and_delete_map_responses() {
    let stub = stub(vec![
        route("GET", "/droplets/555", 200, DROPLET_FIXTURE),
        route("DELETE", "/droplets/555", 204, ""),
        route("DELETE", "/droplets/999", 404, r#"{"message":"not found"}"#),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);

    match DigitalOceanAdapter
        .status(&http, &token(), "555")
        .await
        .unwrap()
    {
        ServerStatus::Active { ip } => assert_eq!(ip, "104.236.32.182"),
        other => panic!("expected Active, got {other:?}"),
    }

    DigitalOceanAdapter
        .delete(&http, &token(), "555")
        .await
        .unwrap();

    let err = DigitalOceanAdapter
        .delete(&http, &token(), "999")
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::NotFound), "{err}");
}

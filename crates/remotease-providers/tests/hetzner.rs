//! Hetzner adapter tests.
//!
//! Fixture-driven per the M3 plan: pure `parse_*` functions are exercised
//! against recorded API responses under `tests/fixtures/`, and the async
//! calls are exercised against a local HTTP/1.1 stub bound to 127.0.0.1 via
//! `HttpClient::with_base_url`. No test here ever reaches
//! api.hetzner.cloud.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use remotease_providers::hetzner;
use remotease_providers::{
    CreateSpec, HetznerAdapter, HttpClient, LinkedToken, ProviderAdapter, ProviderError,
    ServerStatus,
};
use serde_json::{Value, json};

const SERVER_TYPES_FIXTURE: &str = include_str!("fixtures/hz_server_types.json");
const PRICING_FIXTURE: &str = include_str!("fixtures/hz_pricing.json");

const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRemoteaseTestKey00 dev@box";

fn token() -> LinkedToken {
    LinkedToken::new("hz_testtoken")
}

fn spec() -> CreateSpec {
    CreateSpec {
        plan_id: "cx22".to_owned(),
        region: "fsn1".to_owned(),
        name: "web-1".to_owned(),
        ssh_pubkey: PUBKEY.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Curated catalog (offline baseline)
// ---------------------------------------------------------------------------

#[test]
fn curated_catalog_lists_real_plans() {
    let adapter = HetznerAdapter;
    let plans = adapter.curated_plans();
    assert_eq!(plans.len(), 15, "~15 curated Hetzner plans");

    let cheapest = plans
        .iter()
        .min_by(|a, b| a.price_monthly_usd.total_cmp(&b.price_monthly_usd))
        .unwrap();
    assert_eq!(cheapest.id, "cax11");
    assert_eq!(cheapest.price_monthly_usd, 3.79);

    let plan = plans.iter().find(|p| p.id == "cx22").unwrap();
    assert_eq!(plan.vcpus, 2);
    assert_eq!(plan.ram_gb, 4.0);
    assert_eq!(plan.disk_gb, 40);
    assert_eq!(plan.price_monthly_usd, 4.49);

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
    assert!(regions.iter().any(|r| r.id == "fsn1"));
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

#[test]
fn parse_pricing_extracts_min_monthly_and_locations() {
    let body: Value = serde_json::from_str(PRICING_FIXTURE).unwrap();
    let pricing = hetzner::parse_pricing(&body);

    // cx22 is priced at fsn1 (3.79 EUR) and ash (4.49 EUR): the min wins and
    // is converted to USD at the adapter's fixed rate.
    let cx22 = pricing.get("cx22").unwrap();
    assert!(
        (cx22.monthly_usd - 3.79 * hetzner::EUR_USD).abs() < 0.001,
        "cx22 monthly_usd {}",
        cx22.monthly_usd
    );
    assert_eq!(cx22.locations, vec!["fsn1".to_owned(), "ash".to_owned()]);

    let cax11 = pricing.get("cax11").unwrap();
    assert_eq!(cax11.locations, vec!["fsn1".to_owned(), "nbg1".to_owned()]);

    // Pricing rows for types absent from /server_types still parse — they
    // simply never get used by parse_server_types.
    assert!(pricing.contains_key("ghost-type"));

    let empty = hetzner::parse_pricing(&json!({"pricing": {}}));
    assert!(empty.is_empty());
}

#[test]
fn parse_server_types_maps_fixture_and_filters() {
    let types: Value = serde_json::from_str(SERVER_TYPES_FIXTURE).unwrap();
    let pricing: Value = serde_json::from_str(PRICING_FIXTURE).unwrap();
    let pricing = hetzner::parse_pricing(&pricing);
    let plans = hetzner::parse_server_types(&types, &pricing, &HetznerAdapter.regions());

    // 5 types in the fixture: cx11 is deprecated and gah11 has no pricing
    // row — both are dropped.
    assert_eq!(plans.len(), 3);
    assert!(!plans.iter().any(|p| p.id == "cx11"));
    assert!(!plans.iter().any(|p| p.id == "gah11"));

    let plan = plans.iter().find(|p| p.id == "cx22").unwrap();
    assert_eq!(plan.vcpus, 2);
    assert_eq!(plan.ram_gb, 4.0);
    assert_eq!(plan.disk_gb, 40);
    assert!((plan.price_monthly_usd - 3.79 * hetzner::EUR_USD).abs() < 0.001);
    assert_eq!(plan.regions, vec!["fsn1".to_owned(), "ash".to_owned()]);

    // zzz1 is priced but is not a known region — merged out.
    let cx32 = plans.iter().find(|p| p.id == "cx32").unwrap();
    assert_eq!(cx32.regions, vec!["fsn1".to_owned()]);

    let arm = plans.iter().find(|p| p.id == "cax11").unwrap();
    assert_eq!(arm.regions, vec!["fsn1".to_owned(), "nbg1".to_owned()]);
}

#[test]
fn create_request_body_matches_server_shape() {
    let body = hetzner::create_request_body(&spec(), "42");
    assert_eq!(
        body,
        json!({
            "name": "web-1",
            "server_type": "cx22",
            "location": "fsn1",
            "image": "ubuntu-24.04",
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
    assert_eq!(hetzner::find_ssh_key(&body, PUBKEY).as_deref(), Some("9"));
    assert!(hetzner::find_ssh_key(&body, "ssh-ed25519 NOMATCH").is_none());
}

#[test]
fn parse_status_active_only_with_public_ipv4() {
    let running = json!({"server": {"id": 555, "status": "running", "public_net": {
        "ipv4": {"ip": "116.203.42.10", "blocked": false},
        "ipv6": {"ip": "2a01:4f8:c012:83e::/64", "blocked": false},
        "floating_ips": []
    }}});
    match hetzner::parse_server_status(&running) {
        ServerStatus::Active { ip } => assert_eq!(ip, "116.203.42.10"),
        other => panic!("expected Active, got {other:?}"),
    }

    let initializing = json!({"server": {"id": 555, "status": "initializing",
        "public_net": {"ipv4": {"ip": null}}}});
    assert_eq!(
        hetzner::parse_server_status(&initializing),
        ServerStatus::Pending
    );

    // Running but no public IPv4 assigned yet — still provisioning.
    let no_ip = json!({"server": {"id": 555, "status": "running",
        "public_net": {"ipv4": {"ip": null}}}});
    assert_eq!(hetzner::parse_server_status(&no_ip), ServerStatus::Pending);

    let deleting = json!({"server": {"id": 555, "status": "deleting",
        "public_net": {"ipv4": {"ip": null}}}});
    assert!(matches!(
        hetzner::parse_server_status(&deleting),
        ServerStatus::Failed(_)
    ));
}

#[test]
fn parse_created_returns_server_id_and_ip() {
    let body = json!({"server": {"id": 555, "name": "web-1", "status": "running",
        "public_net": {"ipv4": {"ip": "116.203.42.10"}}}, "action": {"id": 1}});
    let created = hetzner::parse_server_created(&body).unwrap();
    assert_eq!(created.server_id, "555");
    assert_eq!(created.ip.as_deref(), Some("116.203.42.10"));

    let pending = json!({"server": {"id": 556, "name": "web-2", "status": "initializing",
        "public_net": {"ipv4": {"ip": null}}}, "action": {"id": 2}});
    let created = hetzner::parse_server_created(&pending).unwrap();
    assert_eq!(created.server_id, "556");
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
        "/servers?per_page=1",
        200,
        r#"{"servers":[],"meta":{"pagination":{"page":1,"total_entries":0}}}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    HetznerAdapter
        .validate_token(&http, &token())
        .await
        .unwrap();
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "GET");
    assert_eq!(requests[0].1, "/servers?per_page=1");
}

#[tokio::test]
async fn validate_token_maps_401_to_unauthorized() {
    let stub = stub(vec![route(
        "GET",
        "/servers?per_page=1",
        401,
        r#"{"error":{"message":"unauthorized","code":"unauthorized"}}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let err = HetznerAdapter
        .validate_token(&http, &token())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Unauthorized), "{err}");
}

#[tokio::test]
async fn fetch_plans_merges_server_types_and_pricing() {
    let stub = stub(vec![
        route(
            "GET",
            "/server_types?per_page=50&page=1",
            200,
            SERVER_TYPES_FIXTURE,
        ),
        route("GET", "/pricing", 200, PRICING_FIXTURE),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let plans = HetznerAdapter.fetch_plans(&http, &token()).await.unwrap();
    assert_eq!(plans.len(), 3);
    let plan = plans.iter().find(|p| p.id == "cx22").unwrap();
    assert!(!plan.regions.iter().any(|r| r == "zzz1"));
    assert!(plan.regions.iter().any(|r| r == "fsn1"));
}

#[tokio::test]
async fn create_uploads_missing_key_then_creates_server() {
    let stub = stub(vec![
        route(
            "GET",
            "/ssh_keys?per_page=50",
            200,
            r#"{"ssh_keys":[{"id":7,"name":"laptop","public_key":"ssh-ed25519 OTHER user@x"}]}"#,
        ),
        route(
            "POST",
            "/ssh_keys",
            201,
            r#"{"ssh_key":{"id":9,"name":"remotease-web-1","public_key":"uploaded","fingerprint":"cc"}}"#,
        ),
        route(
            "POST",
            "/servers",
            201,
            r#"{"server":{"id":555,"name":"web-1","status":"initializing","public_net":{"ipv4":{"ip":null}}},"action":{"id":1}}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let created = HetznerAdapter
        .create(&http, &token(), &spec())
        .await
        .unwrap();
    assert_eq!(created.server_id, "555");
    assert_eq!(created.ip, None);

    let requests = stub.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].0, "GET");
    assert_eq!(requests[0].1, "/ssh_keys?per_page=50");
    assert_eq!(requests[1].0, "POST");
    assert_eq!(requests[1].1, "/ssh_keys");
    let upload: Value = serde_json::from_str(&requests[1].2).unwrap();
    assert_eq!(upload["public_key"], PUBKEY);
    let server: Value = serde_json::from_str(&requests[2].2).unwrap();
    assert_eq!(server["image"], "ubuntu-24.04");
    assert_eq!(server["server_type"], "cx22");
    assert_eq!(server["location"], "fsn1");
    assert_eq!(server["ssh_keys"], json!([9]));
}

#[tokio::test]
async fn create_reuses_existing_key() {
    let stub = stub(vec![
        route(
            "GET",
            "/ssh_keys?per_page=50",
            200,
            "{\"ssh_keys\":[{\"id\":42,\"name\":\"remotease-web-1\",\"public_key\":\"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRemoteaseTestKey00 dev@box\"}]}",
        ),
        route(
            "POST",
            "/servers",
            201,
            r#"{"server":{"id":556,"name":"web-1","status":"initializing","public_net":{"ipv4":{"ip":null}}},"action":{"id":2}}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let created = HetznerAdapter
        .create(&http, &token(), &spec())
        .await
        .unwrap();
    assert_eq!(created.server_id, "556");

    // Key already present → no upload call.
    let requests = stub.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].1, "/ssh_keys?per_page=50");
    let server: Value = serde_json::from_str(&requests[1].2).unwrap();
    assert_eq!(server["ssh_keys"], json!([42]));
}

#[tokio::test]
async fn status_and_delete_map_responses() {
    let stub = stub(vec![
        route(
            "GET",
            "/servers/555",
            200,
            r#"{"server":{"id":555,"name":"web-1","status":"running","public_net":{"ipv4":{"ip":"116.203.42.10","blocked":false},"ipv6":{"ip":"2a01:4f8:c012:83e::/64"},"floating_ips":[]}}}"#,
        ),
        route(
            "DELETE",
            "/servers/555",
            200,
            r#"{"action":{"id":3,"command":"delete_server","status":"success"}}"#,
        ),
        route(
            "DELETE",
            "/servers/999",
            404,
            r#"{"error":{"message":"server not found","code":"not_found"}}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);

    match HetznerAdapter.status(&http, &token(), "555").await.unwrap() {
        ServerStatus::Active { ip } => assert_eq!(ip, "116.203.42.10"),
        other => panic!("expected Active, got {other:?}"),
    }

    HetznerAdapter.delete(&http, &token(), "555").await.unwrap();

    let err = HetznerAdapter
        .delete(&http, &token(), "999")
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::NotFound), "{err}");
}

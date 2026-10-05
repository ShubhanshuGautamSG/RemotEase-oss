//! Vultr adapter tests.
//!
//! Fixture-driven per the M3 plan: pure `parse_*` functions are exercised
//! against recorded API responses under `tests/fixtures/`, and the async
//! calls are exercised against a local HTTP/1.1 stub bound to 127.0.0.1 via
//! `HttpClient::with_base_url`. No test here ever reaches api.vultr.com.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use remotease_providers::vultr;
use remotease_providers::{
    CreateSpec, HttpClient, LinkedToken, ProviderAdapter, ProviderError, ServerStatus, VultrAdapter,
};
use serde_json::{Value, json};

const PLANS_FIXTURE: &str = include_str!("fixtures/vultr_plans.json");

const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRemoteaseTestKey00 dev@box";

fn token() -> LinkedToken {
    LinkedToken::new("vultr_testtoken")
}

fn spec() -> CreateSpec {
    CreateSpec {
        plan_id: "vc2-1c-1gb".to_owned(),
        region: "ewr".to_owned(),
        name: "web-1".to_owned(),
        ssh_pubkey: PUBKEY.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Curated catalog (offline baseline)
// ---------------------------------------------------------------------------

#[test]
fn curated_catalog_lists_real_plans() {
    let adapter = VultrAdapter;
    let plans = adapter.curated_plans();
    assert_eq!(plans.len(), 15, "~15 curated Vultr plans");

    let cheapest = plans
        .iter()
        .min_by(|a, b| a.price_monthly_usd.total_cmp(&b.price_monthly_usd))
        .unwrap();
    assert_eq!(cheapest.id, "vc2-1c-1gb");
    assert_eq!(cheapest.price_monthly_usd, 5.0);

    let plan = plans.iter().find(|p| p.id == "vhf-2c-4gb").unwrap();
    assert_eq!(plan.vcpus, 2);
    assert_eq!(plan.ram_gb, 4.0);
    assert_eq!(plan.disk_gb, 128);
    assert_eq!(plan.price_monthly_usd, 18.0);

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
    assert!(regions.iter().any(|r| r.id == "ewr"));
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
fn parse_plans_maps_fixture_and_filters() {
    let body: Value = serde_json::from_str(PLANS_FIXTURE).unwrap();
    let plans = vultr::parse_plans(&body, &VultrAdapter.regions());

    // 5 rows in the fixture: vcg-a16 is a GPU tier (not a standard cloud
    // plan) and vc2-free is priceless — both are dropped.
    assert_eq!(plans.len(), 3);
    assert!(!plans.iter().any(|p| p.id == "vcg-a16-1c-16g-2s"));
    assert!(!plans.iter().any(|p| p.id == "vc2-free"));

    let plan = plans.iter().find(|p| p.id == "vc2-1c-1gb").unwrap();
    assert_eq!(plan.vcpus, 1);
    assert_eq!(plan.ram_gb, 1.0);
    assert_eq!(plan.disk_gb, 25);
    assert_eq!(plan.price_monthly_usd, 5.0);
    assert_eq!(
        plan.regions,
        vec!["ewr".to_owned(), "lax".to_owned(), "ams".to_owned()]
    );

    // "zzz" is not a known region — merged out, leaving only "ord".
    let vhp = plans.iter().find(|p| p.id == "vhp-4c-8gb").unwrap();
    assert_eq!(vhp.regions, vec!["ord".to_owned()]);

    let malformed = vultr::parse_plans(&json!({"plans": "nope"}), &VultrAdapter.regions());
    assert!(malformed.is_empty());
}

#[test]
fn find_ubuntu_os_id_picks_2404_x64() {
    let body = json!({"os": [
        {"id": 2284, "name": "Ubuntu 24.04 LTS x64", "arch": "x64", "family": "ubuntu"},
        {"id": 2136, "name": "Ubuntu 22.04 LTS x64", "arch": "x64", "family": "ubuntu"},
        {"id": 1869, "name": "Debian 12 x64 (bookworm)", "arch": "x64", "family": "debian"},
        {"id": 2285, "name": "Ubuntu 24.04 LTS AArch64", "arch": "aarch64", "family": "ubuntu"}
    ]});
    assert_eq!(vultr::find_ubuntu_os_id(&body), Some(2284));

    let none = json!({"os": [{"id": 1, "name": "FreeBSD", "arch": "x64", "family": "bsd"}]});
    assert_eq!(vultr::find_ubuntu_os_id(&none), None);
}

#[test]
fn create_request_body_matches_instance_shape() {
    let body = vultr::create_request_body(&spec(), "key-uuid-9", 2284);
    assert_eq!(
        body,
        json!({
            "region": "ewr",
            "plan": "vc2-1c-1gb",
            "label": "web-1",
            "os_id": 2284,
            "sshkey_id": ["key-uuid-9"]
        })
    );
}

#[test]
fn find_ssh_key_matches_by_ssh_key_field() {
    let body = json!({
        "ssh_keys": [
            {"id": "key-1", "name": "laptop", "ssh_key": "ssh-ed25519 OTHERKEY user@x", "date_created": "2026-01-01T00:00:00+00:00"},
            {"id": "key-2", "name": "remotease", "ssh_key": PUBKEY, "date_created": "2026-01-02T00:00:00+00:00"}
        ]
    });
    assert_eq!(vultr::find_ssh_key(&body, PUBKEY).as_deref(), Some("key-2"));
    assert!(vultr::find_ssh_key(&body, "ssh-ed25519 NOMATCH").is_none());
}

#[test]
fn parse_status_active_only_with_main_ip() {
    let active = json!({"instance": {"id": "inst-1", "status": "active",
        "main_ip": "149.28.42.10", "power_status": "running", "server_state": "ok"}});
    match vultr::parse_instance_status(&active) {
        ServerStatus::Active { ip } => assert_eq!(ip, "149.28.42.10"),
        other => panic!("expected Active, got {other:?}"),
    }

    // Vultr reports "0.0.0.0" while an instance is still provisioning.
    let pending = json!({"instance": {"id": "inst-1", "status": "pending",
        "main_ip": "0.0.0.0", "power_status": "running", "server_state": "installing"}});
    assert_eq!(
        vultr::parse_instance_status(&pending),
        ServerStatus::Pending
    );

    // Active but no usable IP yet — still provisioning.
    let no_ip = json!({"instance": {"id": "inst-1", "status": "active", "main_ip": "0.0.0.0"}});
    assert_eq!(vultr::parse_instance_status(&no_ip), ServerStatus::Pending);

    let suspended = json!({"instance": {"id": "inst-1", "status": "suspended",
        "main_ip": "149.28.42.10"}});
    assert!(matches!(
        vultr::parse_instance_status(&suspended),
        ServerStatus::Failed(_)
    ));
}

#[test]
fn parse_created_returns_server_id_and_ip() {
    let body = json!({"instance": {"id": "inst-9", "status": "pending",
        "main_ip": "0.0.0.0", "label": "web-1"}});
    let created = vultr::parse_instance_created(&body).unwrap();
    assert_eq!(created.server_id, "inst-9");
    assert_eq!(created.ip, None);

    let with_ip = json!({"instance": {"id": "inst-10", "status": "active",
        "main_ip": "149.28.42.11"}});
    let created = vultr::parse_instance_created(&with_ip).unwrap();
    assert_eq!(created.server_id, "inst-10");
    assert_eq!(created.ip.as_deref(), Some("149.28.42.11"));

    let missing = vultr::parse_instance_created(&json!({"unexpected": true}));
    assert!(missing.is_err());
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
        r#"{"account":{"balance":-10.0,"pending_charges":"1.25","name":"dev","email":"dev@box","acls":[]}}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    VultrAdapter.validate_token(&http, &token()).await.unwrap();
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
        r#"{"error":"Invalid API token","status":401}"#,
    )]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let err = VultrAdapter
        .validate_token(&http, &token())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Unauthorized), "{err}");
}

#[tokio::test]
async fn fetch_plans_uses_plans_endpoint() {
    // The fixture carries a `meta.links.next` cursor, so the adapter must
    // follow it — page 2 merges one more plan into the catalog.
    let stub = stub(vec![
        route("GET", "/plans?per_page=100", 200, PLANS_FIXTURE),
        route(
            "GET",
            "/plans?per_page=100&cursor=WXpJaVlYUkZiSHBPWlQwOUlmcDk%3D",
            200,
            r#"{"plans":[{"id":"vhp-1c-1gb-p2","vcpu_count":1,"ram":1024,"disk":25,"disk_count":1,"bandwidth":1,"monthly_cost":10,"type":"vhp","locations":["ord"]}],"meta":{"total":6,"links":{"next":""}}}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let plans = VultrAdapter.fetch_plans(&http, &token()).await.unwrap();
    assert_eq!(plans.len(), 4);
    let plan = plans.iter().find(|p| p.id == "vhp-4c-8gb").unwrap();
    assert!(!plan.regions.iter().any(|r| r == "zzz"));
    assert!(plan.regions.iter().any(|r| r == "ord"));
    assert!(
        plans.iter().any(|p| p.id == "vhp-1c-1gb-p2"),
        "page-2 plans must merge into the catalog"
    );
}

#[tokio::test]
async fn create_uploads_missing_key_then_creates_instance() {
    let stub = stub(vec![
        route(
            "GET",
            "/ssh-keys?per_page=100",
            200,
            r#"{"ssh_keys":[{"id":"key-1","name":"laptop","ssh_key":"ssh-ed25519 OTHER user@x"}],"meta":{"total":1}}"#,
        ),
        route(
            "POST",
            "/ssh-keys",
            200,
            r#"{"ssh_key":{"id":"key-2","name":"remotease-web-1","ssh_key":"uploaded"}}"#,
        ),
        route(
            "GET",
            "/os?per_page=100",
            200,
            r#"{"os":[{"id":2284,"name":"Ubuntu 24.04 LTS x64","arch":"x64","family":"ubuntu"},{"id":2136,"name":"Ubuntu 22.04 LTS x64","arch":"x64","family":"ubuntu"}],"meta":{"total":2}}"#,
        ),
        route(
            "POST",
            "/instances",
            202,
            r#"{"instance":{"id":"inst-9","status":"pending","main_ip":"0.0.0.0","label":"web-1"}}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let created = VultrAdapter.create(&http, &token(), &spec()).await.unwrap();
    assert_eq!(created.server_id, "inst-9");
    assert_eq!(created.ip, None);

    let requests = stub.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].0, "GET");
    assert_eq!(requests[0].1, "/ssh-keys?per_page=100");
    assert_eq!(requests[1].0, "POST");
    assert_eq!(requests[1].1, "/ssh-keys");
    let upload: Value = serde_json::from_str(&requests[1].2).unwrap();
    assert_eq!(upload["ssh_key"], PUBKEY);
    assert_eq!(requests[2].0, "GET");
    assert_eq!(requests[2].1, "/os?per_page=100");
    let instance: Value = serde_json::from_str(&requests[3].2).unwrap();
    assert_eq!(instance["region"], "ewr");
    assert_eq!(instance["plan"], "vc2-1c-1gb");
    assert_eq!(instance["label"], "web-1");
    assert_eq!(instance["os_id"], 2284);
    assert_eq!(instance["sshkey_id"], json!(["key-2"]));
}

#[tokio::test]
async fn create_reuses_existing_key() {
    let stub = stub(vec![
        route(
            "GET",
            "/ssh-keys?per_page=100",
            200,
            "{\"ssh_keys\":[{\"id\":\"key-2\",\"name\":\"remotease-web-1\",\"ssh_key\":\"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRemoteaseTestKey00 dev@box\"}]}",
        ),
        route(
            "GET",
            "/os?per_page=100",
            200,
            r#"{"os":[{"id":2284,"name":"Ubuntu 24.04 LTS x64","arch":"x64","family":"ubuntu"}]}"#,
        ),
        route(
            "POST",
            "/instances",
            202,
            r#"{"instance":{"id":"inst-10","status":"pending","main_ip":"0.0.0.0","label":"web-1"}}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);
    let created = VultrAdapter.create(&http, &token(), &spec()).await.unwrap();
    assert_eq!(created.server_id, "inst-10");

    // Key already present → no upload call.
    let requests = stub.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].1, "/ssh-keys?per_page=100");
    assert_eq!(requests[1].1, "/os?per_page=100");
    let instance: Value = serde_json::from_str(&requests[2].2).unwrap();
    assert_eq!(instance["sshkey_id"], json!(["key-2"]));
}

#[tokio::test]
async fn status_and_delete_map_responses() {
    let stub = stub(vec![
        route(
            "GET",
            "/instances/inst-9",
            200,
            r#"{"instance":{"id":"inst-9","status":"active","main_ip":"149.28.42.10","power_status":"running","server_state":"ok"}}"#,
        ),
        route("DELETE", "/instances/inst-9", 204, ""),
        route(
            "DELETE",
            "/instances/inst-999",
            404,
            r#"{"error":"Invalid instance","status":404}"#,
        ),
    ]);
    let http = HttpClient::new().with_base_url(&stub.base);

    match VultrAdapter
        .status(&http, &token(), "inst-9")
        .await
        .unwrap()
    {
        ServerStatus::Active { ip } => assert_eq!(ip, "149.28.42.10"),
        other => panic!("expected Active, got {other:?}"),
    }

    VultrAdapter
        .delete(&http, &token(), "inst-9")
        .await
        .unwrap();

    let err = VultrAdapter
        .delete(&http, &token(), "inst-999")
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::NotFound), "{err}");
}

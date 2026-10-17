//! Oracle Cloud adapter tests.
//!
//! Pure functions (credential parsing, request signing, body builders) are
//! checked directly; the async calls run against a scripted local HTTP stub
//! bound to 127.0.0.1 via `HttpClient::with_base_url`. Nothing here reaches
//! oraclecloud.com. The RSA key under `tests/fixtures/oci_test_key_*` is a
//! throwaway generated for these tests only — it is not an Oracle key.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use remotease_providers::oracle::{self, Credentials};
use remotease_providers::{
    AdapterRegistry, CreateSpec, HttpClient, LinkedToken, OracleAdapter, ProviderAdapter,
    ProviderError, ServerStatus,
};
use reqwest::Method;
use serde_json::{Value, json};

const KEY_PKCS8: &str = include_str!("fixtures/oci_test_key_pkcs8.pem");
const KEY_PKCS1: &str = include_str!("fixtures/oci_test_key_pkcs1.pem");
const PUBKEY_DER: &[u8] = include_bytes!("fixtures/oci_test_key.pub.der");

const TENANCY: &str = "ocid1.tenancy.oc1..aaaatenancy";
const USER: &str = "ocid1.user.oc1..aaaauser";
const FP: &str = "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99";
const SSH_PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIRemoteaseTestKey00 dev@box";

fn paste(key: &str) -> String {
    format!(
        "[DEFAULT]\nuser={USER}\nfingerprint={FP}\ntenancy={TENANCY}\nregion=us-ashburn-1\n\
         key_file=<path to your private keyfile> # TODO\n\n{key}"
    )
}

fn token() -> LinkedToken {
    LinkedToken::new(paste(KEY_PKCS8))
}

fn creds() -> Credentials {
    oracle::parse_credentials(&paste(KEY_PKCS8)).unwrap()
}

fn spec(plan: &str) -> CreateSpec {
    CreateSpec {
        plan_id: plan.to_owned(),
        region: "home".to_owned(),
        name: "free-1".to_owned(),
        ssh_pubkey: SSH_PUBKEY.to_owned(),
    }
}

// ——— catalog ———

#[test]
fn catalog_is_the_always_free_set_and_all_free() {
    let a = OracleAdapter;
    let plans = a.curated_plans();
    let ids: Vec<_> = plans.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["a1-2-12", "a1-1-6", "e2-micro"]);
    assert!(plans.iter().all(|p| p.price_monthly_usd == 0.0));
    assert!(plans.iter().all(|p| p.regions == ["home"]));
    assert_eq!(a.regions().len(), 1);
    assert!(a.catalog_verified_at().is_some());
    // The free tier caps A1 at 2 OCPU / 12 GB in total: no plan exceeds it.
    assert!(
        plans
            .iter()
            .filter(|p| p.id.starts_with("a1"))
            .all(|p| p.vcpus <= 2 && p.ram_gb <= 12.0)
    );
    // Every plan maps to a launchable shape.
    for p in &plans {
        assert!(oracle::shape_for_plan(&p.id).is_some(), "{}", p.id);
    }
}

#[test]
fn oracle_is_registered() {
    let reg = AdapterRegistry::new();
    assert_eq!(
        reg.get("oracle").unwrap().name(),
        "Oracle Cloud (Always Free)"
    );
}

// ——— credentials ———

#[test]
fn parses_the_console_paste_with_either_key_format() {
    for key in [KEY_PKCS8, KEY_PKCS1] {
        let c = oracle::parse_credentials(&paste(key)).unwrap();
        assert_eq!(c.tenancy, TENANCY);
        assert_eq!(c.user, USER);
        assert_eq!(c.fingerprint, FP);
        assert_eq!(c.region, "us-ashburn-1");
    }
}

#[test]
fn bad_pastes_get_a_plain_message_that_never_echoes_the_key() {
    let secret_line = KEY_PKCS8.lines().nth(2).unwrap();
    let cases: Vec<(String, &str)> = vec![
        (
            paste(KEY_PKCS8).replace("fingerprint=", "fp="),
            "fingerprint",
        ),
        (paste(KEY_PKCS8).replace(FP, "nope"), "fingerprint"),
        (
            paste(KEY_PKCS8).replace("us-ashburn-1", "Ashburn"),
            "region",
        ),
        (paste(KEY_PKCS8).replace(TENANCY, "ocid1.user.x"), "tenancy"),
        (paste("").to_string(), "private key"),
        (
            paste(
                "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
            ),
            "passphrase",
        ),
        (
            paste("-----BEGIN PRIVATE KEY-----\n!!!!\n-----END PRIVATE KEY-----\n"),
            "base64",
        ),
    ];
    for (input, expect) in cases {
        let err = oracle::parse_credentials(&input)
            .err()
            .expect("should be rejected");
        assert!(err.contains(expect), "{err:?} should mention {expect:?}");
        assert!(!err.contains(secret_line), "error leaked key material");
    }
}

// ——— signing ———

#[test]
fn http_date_matches_rfc7231() {
    assert_eq!(oracle::http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    assert_eq!(
        oracle::http_date(1388957500),
        "Sun, 05 Jan 2014 21:31:40 GMT"
    );
    assert_eq!(
        oracle::http_date(1709208000),
        "Thu, 29 Feb 2024 12:00:00 GMT"
    );
    assert_eq!(
        oracle::http_date(1792155909),
        "Fri, 16 Oct 2026 13:05:09 GMT"
    );
}

fn verify(signed: &oracle::Signed, signing_string: &str) {
    let sig_b64 = signed
        .authorization
        .split("signature=\"")
        .nth(1)
        .unwrap()
        .trim_end_matches('"');
    let sig = B64.decode(sig_b64).unwrap();
    ring::signature::UnparsedPublicKey::new(
        &ring::signature::RSA_PKCS1_2048_8192_SHA256,
        PUBKEY_DER,
    )
    .verify(signing_string.as_bytes(), &sig)
    .expect("signature verifies against the public key");
}

#[test]
fn get_requests_sign_target_host_and_date() {
    let c = creds();
    let target = "/20160918/instances?compartmentId=ocid1.x&displayName=a%20b";
    let date = "Thu, 05 Jan 2014 21:31:40 GMT";
    let s = oracle::sign(
        &c,
        &Method::GET,
        target,
        "iaas.us-ashburn-1.oraclecloud.com",
        date,
        None,
    )
    .unwrap();
    assert!(s.authorization.starts_with("Signature version=\"1\","));
    assert!(
        s.authorization
            .contains(&format!("keyId=\"{TENANCY}/{USER}/{FP}\""))
    );
    assert!(s.authorization.contains("algorithm=\"rsa-sha256\""));
    assert!(
        s.authorization
            .contains("headers=\"(request-target) host date\"")
    );
    assert!(s.content_sha256.is_none());
    verify(
        &s,
        &format!(
            "(request-target): get {target}\nhost: iaas.us-ashburn-1.oraclecloud.com\ndate: {date}"
        ),
    );
}

#[test]
fn post_requests_also_sign_body_hash_type_and_length() {
    let c = creds();
    let body = br#"{"a":1}"#;
    let date = "Thu, 05 Jan 2014 21:31:40 GMT";
    let s = oracle::sign(
        &c,
        &Method::POST,
        "/20160918/vcns",
        "h.example",
        date,
        Some(body),
    )
    .unwrap();
    let sha = B64.encode(ring::digest::digest(&ring::digest::SHA256, body));
    assert_eq!(s.content_sha256.as_deref(), Some(sha.as_str()));
    assert_eq!(s.content_length, Some(body.len()));
    assert!(s.authorization.contains(
        "headers=\"(request-target) host date x-content-sha256 content-type content-length\""
    ));
    verify(
        &s,
        &format!(
            "(request-target): post /20160918/vcns\nhost: h.example\ndate: {date}\n\
             x-content-sha256: {sha}\ncontent-type: application/json\ncontent-length: 7"
        ),
    );
    // A tampered target must not verify.
    let sig_ok = std::panic::catch_unwind(|| {
        verify(
            &s,
            "(request-target): post /20160918/other\nhost: h.example\ndate: x",
        )
    });
    assert!(sig_ok.is_err());
}

// ——— pure builders / parsers ———

#[test]
fn launch_body_has_the_free_tier_shape_and_cloud_init() {
    let shape = oracle::shape_for_plan("a1-2-12").unwrap();
    let b = oracle::launch_body(&spec("a1-2-12"), &shape, TENANCY, "AD-1", "img", "sub");
    assert_eq!(b["shape"], "VM.Standard.A1.Flex");
    assert_eq!(b["shapeConfig"], json!({"ocpus": 2.0, "memoryInGBs": 12.0}));
    assert_eq!(b["availabilityDomain"], "AD-1");
    assert_eq!(b["createVnicDetails"]["assignPublicIp"], true);
    assert_eq!(b["sourceDetails"]["bootVolumeSizeInGBs"], 100);
    assert_eq!(b["metadata"]["ssh_authorized_keys"], SSH_PUBKEY);
    let ud = String::from_utf8(
        B64.decode(b["metadata"]["user_data"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(ud.starts_with("#cloud-config") && ud.contains("disable_root: false"));

    let micro = oracle::shape_for_plan("e2-micro").unwrap();
    let b = oracle::launch_body(&spec("e2-micro"), &micro, TENANCY, "AD-1", "img", "sub");
    assert_eq!(b["shape"], "VM.Standard.E2.1.Micro");
    assert!(
        b.get("shapeConfig").is_none(),
        "fixed shapes take no shapeConfig"
    );
    assert!(oracle::shape_for_plan("g6-nanode-1").is_none());
}

#[test]
fn parsers_read_oci_replies() {
    let ads = json!([{"name":"Pjwf:IAD-AD-1","id":"x"},{"name":"Pjwf:IAD-AD-2","id":"y"}]);
    assert_eq!(
        oracle::parse_availability_domains(&ads),
        ["Pjwf:IAD-AD-1", "Pjwf:IAD-AD-2"]
    );
    assert_eq!(
        oracle::parse_availability_domains(&json!({})),
        Vec::<String>::new()
    );
    assert_eq!(
        oracle::parse_first_id(&json!([{"id":"img1"},{"id":"img2"}])).as_deref(),
        Some("img1")
    );
    assert_eq!(oracle::parse_first_id(&json!([])), None);

    let running = json!({"lifecycleState":"RUNNING"});
    assert_eq!(
        oracle::parse_instance_state(&running, None),
        ServerStatus::Pending
    );
    assert_eq!(
        oracle::parse_instance_state(&running, Some("1.2.3.4")),
        ServerStatus::Active {
            ip: "1.2.3.4".into()
        }
    );
    assert_eq!(
        oracle::parse_instance_state(&json!({"lifecycleState":"PROVISIONING"}), None),
        ServerStatus::Pending
    );
    assert!(matches!(
        oracle::parse_instance_state(&json!({"lifecycleState":"TERMINATED"}), None),
        ServerStatus::Failed(m) if m.contains("terminated")
    ));
}

#[test]
fn capacity_errors_are_recognised() {
    assert!(oracle::is_capacity_error(&ProviderError::api(
        500,
        "Out of host capacity."
    )));
    assert!(!oracle::is_capacity_error(&ProviderError::api(
        400,
        "LimitExceeded"
    )));
    assert!(!oracle::is_capacity_error(&ProviderError::NotFound));
}

// ——— scripted stub server ———

#[derive(Clone)]
struct Seen {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Stub {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
    fn count(&self, method: &str, prefix: &str) -> usize {
        self.seen()
            .iter()
            .filter(|s| s.method == method && s.path.starts_with(prefix))
            .count()
    }
}

/// (method, path-prefix, [status, body]...) — successive matching requests
/// get successive replies; the last repeats. Unscripted → 500 "unscripted".
type Script = Vec<(&'static str, &'static str, Vec<(u16, String)>)>;

fn stub(script: Script) -> Stub {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let hits: Arc<Mutex<HashMap<usize, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() || line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (method, path) = (
                parts.next().unwrap().to_owned(),
                parts.next().unwrap().to_owned(),
            );
            let mut headers = HashMap::new();
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            let len: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            log.lock().unwrap().push(Seen {
                method: method.clone(),
                path: path.clone(),
                headers,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
            let reply = script
                .iter()
                .enumerate()
                .find(|(_, (m, p, _))| *m == method && path.contains(p))
                .map(|(i, (_, _, replies))| {
                    let mut h = hits.lock().unwrap();
                    let n = h.entry(i).or_insert(0);
                    let r = replies[(*n).min(replies.len() - 1)].clone();
                    *n += 1;
                    r
                })
                .unwrap_or((500, r#"{"message":"unscripted"}"#.to_owned()));
            let body = reply.1;
            let resp = format!(
                "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                reply.0,
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    Stub {
        base: format!("http://127.0.0.1:{port}"),
        seen,
    }
}

fn ok(v: Value) -> (u16, String) {
    (200, v.to_string())
}

/// Everything a brand-new tenancy lacks: no VCN, gateway or subnet.
fn fresh_network() -> Script {
    vec![
        ("GET", "/vcns?", vec![ok(json!([]))]),
        (
            "POST",
            "/vcns",
            vec![ok(
                json!({"id":"vcn1","lifecycleState":"PROVISIONING","defaultRouteTableId":"rt1"}),
            )],
        ),
        (
            "GET",
            "/vcns/vcn1",
            vec![ok(json!({"id":"vcn1","lifecycleState":"AVAILABLE"}))],
        ),
        ("GET", "/internetGateways?", vec![ok(json!([]))]),
        ("POST", "/internetGateways", vec![ok(json!({"id":"igw1"}))]),
        (
            "GET",
            "/routeTables/rt1",
            vec![ok(json!({"routeRules":[]}))],
        ),
        ("PUT", "/routeTables/rt1", vec![ok(json!({}))]),
        ("GET", "/subnets?", vec![ok(json!([]))]),
        (
            "POST",
            "/subnets",
            vec![ok(json!({"id":"sub1","lifecycleState":"PROVISIONING"}))],
        ),
        (
            "GET",
            "/subnets/sub1",
            vec![ok(json!({"id":"sub1","lifecycleState":"AVAILABLE"}))],
        ),
    ]
}

fn compute_basics() -> Script {
    vec![
        (
            "GET",
            "/availabilityDomains",
            vec![ok(json!([{"name":"AD-1"},{"name":"AD-2"},{"name":"AD-3"}]))],
        ),
        ("GET", "/images?", vec![ok(json!([{"id":"img-ubuntu"}]))]),
    ]
}

// ——— async flows ———

#[tokio::test]
async fn check_token_signs_a_read_of_the_user() {
    let s = stub(vec![("GET", "/users/", vec![ok(json!({"id": USER}))])]);
    let http = HttpClient::new().with_base_url(&s.base);
    OracleAdapter.check_token(&http, &token()).await.unwrap();
    let seen = s.seen();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].path.starts_with("/20160918/users/ocid1.user."),
        "{}",
        seen[0].path
    );
    assert!(seen[0].headers["authorization"].starts_with("Signature version=\"1\""));
    assert!(seen[0].headers.contains_key("date"));
}

#[tokio::test]
async fn check_token_rejects_a_bad_paste_without_calling_oracle() {
    let s = stub(vec![]);
    let http = HttpClient::new().with_base_url(&s.base);
    let err = OracleAdapter
        .check_token(&http, &LinkedToken::new("hello"))
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Unauthorized { .. }), "{err:?}");
    assert!(s.seen().is_empty());
}

#[tokio::test]
async fn check_token_maps_a_401_to_unauthorized() {
    let s = stub(vec![(
        "GET",
        "/users/",
        vec![(
            401,
            r#"{"code":"NotAuthenticated","message":"bad signature"}"#.into(),
        )],
    )]);
    let http = HttpClient::new().with_base_url(&s.base);
    let err = OracleAdapter
        .check_token(&http, &token())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Unauthorized { .. }), "{err:?}");
}

#[tokio::test]
async fn create_builds_the_network_then_launches() {
    let mut script = fresh_network();
    script.extend(compute_basics());
    script.push((
        "POST",
        "/instances",
        vec![ok(json!({"id":"inst1","lifecycleState":"PROVISIONING"}))],
    ));
    let s = stub(script);
    let http = HttpClient::new().with_base_url(&s.base);

    let made = OracleAdapter
        .create(&http, &token(), &spec("a1-2-12"))
        .await
        .unwrap();
    assert_eq!(made.server_id, "inst1");
    assert_eq!(made.ip, None);

    assert_eq!(s.count("POST", "/20160918/vcns"), 1);
    assert_eq!(s.count("POST", "/20160918/internetGateways"), 1);
    assert_eq!(s.count("PUT", "/20160918/routeTables/rt1"), 1);
    assert_eq!(s.count("POST", "/20160918/subnets"), 1);
    let launch = s
        .seen()
        .into_iter()
        .find(|r| r.path == "/20160918/instances")
        .unwrap();
    let body: Value = serde_json::from_str(&launch.body).unwrap();
    assert_eq!(body["availabilityDomain"], "AD-1");
    assert_eq!(body["createVnicDetails"]["subnetId"], "sub1");
    assert_eq!(body["sourceDetails"]["imageId"], "img-ubuntu");
    // POSTs are signed with the body hash.
    assert!(launch.headers["authorization"].contains("x-content-sha256"));
    assert!(launch.headers.contains_key("x-content-sha256"));
    // The route sends everything via the new gateway.
    let route = s.seen().into_iter().find(|r| r.method == "PUT").unwrap();
    assert!(route.body.contains("igw1") && route.body.contains("0.0.0.0/0"));
}

#[tokio::test]
async fn create_reuses_an_existing_network() {
    let mut script: Script = vec![
        (
            "GET",
            "/vcns?",
            vec![ok(
                json!([{"id":"vcn1","lifecycleState":"AVAILABLE","defaultRouteTableId":"rt1"}]),
            )],
        ),
        (
            "GET",
            "/internetGateways?",
            vec![ok(json!([{"id":"igw1"}]))],
        ),
        (
            "GET",
            "/routeTables/rt1",
            vec![ok(json!({"routeRules":[{"networkEntityId":"igw1"}]}))],
        ),
        ("GET", "/subnets?", vec![ok(json!([{"id":"sub1"}]))]),
        ("POST", "/instances", vec![ok(json!({"id":"inst9"}))]),
    ];
    script.extend(compute_basics());
    let s = stub(script);
    let http = HttpClient::new().with_base_url(&s.base);
    OracleAdapter
        .create(&http, &token(), &spec("e2-micro"))
        .await
        .unwrap();
    for (m, p) in [
        ("POST", "/20160918/vcns"),
        ("POST", "/20160918/internetGateways"),
        ("PUT", "/20160918/routeTables"),
        ("POST", "/20160918/subnets"),
    ] {
        assert_eq!(
            s.count(m, p),
            0,
            "{m} {p} must not repeat on an existing network"
        );
    }
}

fn existing_network() -> Script {
    vec![
        (
            "GET",
            "/vcns?",
            vec![ok(
                json!([{"id":"vcn1","lifecycleState":"AVAILABLE","defaultRouteTableId":"rt1"}]),
            )],
        ),
        (
            "GET",
            "/internetGateways?",
            vec![ok(json!([{"id":"igw1"}]))],
        ),
        (
            "GET",
            "/routeTables/rt1",
            vec![ok(json!({"routeRules":[{"networkEntityId":"igw1"}]}))],
        ),
        ("GET", "/subnets?", vec![ok(json!([{"id":"sub1"}]))]),
    ]
}

#[tokio::test]
async fn create_falls_through_availability_domains_on_capacity_errors() {
    let capacity = (
        500,
        r#"{"code":"InternalError","message":"Out of host capacity."}"#.to_owned(),
    );
    let mut script = existing_network();
    script.extend(compute_basics());
    script.push((
        "POST",
        "/instances",
        vec![capacity.clone(), capacity, ok(json!({"id":"inst3"}))],
    ));
    let s = stub(script);
    let http = HttpClient::new().with_base_url(&s.base);
    let made = OracleAdapter
        .create(&http, &token(), &spec("a1-1-6"))
        .await
        .unwrap();
    assert_eq!(made.server_id, "inst3");
    let ads: Vec<String> = s
        .seen()
        .iter()
        .filter(|r| r.path == "/20160918/instances")
        .map(|r| {
            serde_json::from_str::<Value>(&r.body).unwrap()["availabilityDomain"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(ads, ["AD-1", "AD-2", "AD-3"]);
}

#[tokio::test]
async fn create_explains_when_every_domain_is_full() {
    let capacity = (500, r#"{"message":"Out of host capacity."}"#.to_owned());
    let mut script = existing_network();
    script.extend(compute_basics());
    script.push(("POST", "/instances", vec![capacity]));
    let s = stub(script);
    let http = HttpClient::new().with_base_url(&s.base);
    let err = OracleAdapter
        .create(&http, &token(), &spec("a1-2-12"))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("no free capacity") && msg.contains("AMD Micro"),
        "{msg}"
    );
    assert_eq!(s.count("POST", "/20160918/instances"), 3);
}

#[tokio::test]
async fn create_stops_on_a_non_capacity_error() {
    let mut script = existing_network();
    script.extend(compute_basics());
    script.push((
        "POST",
        "/instances",
        vec![(
            400,
            r#"{"code":"LimitExceeded","message":"limit reached"}"#.into(),
        )],
    ));
    let s = stub(script);
    let http = HttpClient::new().with_base_url(&s.base);
    let err = OracleAdapter
        .create(&http, &token(), &spec("a1-2-12"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("limit reached"), "{err}");
    assert_eq!(
        s.count("POST", "/20160918/instances"),
        1,
        "no retry on other errors"
    );
}

#[tokio::test]
async fn create_refuses_a_non_home_region_and_unknown_plans() {
    let s = stub(vec![]);
    let http = HttpClient::new().with_base_url(&s.base);
    let mut other = spec("a1-2-12");
    other.region = "eu-frankfurt-1".into();
    let e = OracleAdapter
        .create(&http, &token(), &other)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("home region"), "{e}");
    let e = OracleAdapter
        .create(&http, &token(), &spec("nope"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("unknown plan"), "{e}");
    assert!(s.seen().is_empty(), "validation happens before any call");
}

#[tokio::test]
async fn status_reports_pending_then_the_public_ip() {
    let s = stub(vec![
        (
            "GET",
            "/instances/inst1",
            vec![
                ok(json!({"lifecycleState":"PROVISIONING"})),
                ok(json!({"lifecycleState":"RUNNING"})),
            ],
        ),
        (
            "GET",
            "/vnicAttachments",
            vec![ok(json!([{"vnicId":"vnic1","lifecycleState":"ATTACHED"}]))],
        ),
        (
            "GET",
            "/vnics/vnic1",
            vec![ok(json!({"publicIp":"203.0.113.9"}))],
        ),
    ]);
    let http = HttpClient::new().with_base_url(&s.base);
    assert_eq!(
        OracleAdapter
            .status(&http, &token(), "inst1")
            .await
            .unwrap(),
        ServerStatus::Pending
    );
    assert_eq!(
        OracleAdapter
            .status(&http, &token(), "inst1")
            .await
            .unwrap(),
        ServerStatus::Active {
            ip: "203.0.113.9".into()
        }
    );
}

#[tokio::test]
async fn delete_terminates_the_instance_and_its_boot_volume() {
    let s = stub(vec![(
        "DELETE",
        "/instances/inst1",
        vec![(204, String::new())],
    )]);
    let http = HttpClient::new().with_base_url(&s.base);
    OracleAdapter
        .delete(&http, &token(), "inst1")
        .await
        .unwrap();
    let seen = s.seen();
    assert_eq!(seen[0].method, "DELETE");
    assert!(
        seen[0].path.ends_with("preserveBootVolume=false"),
        "{}",
        seen[0].path
    );
}

#[tokio::test]
async fn the_private_key_never_appears_in_a_request_or_error() {
    let s = stub(vec![(
        "GET",
        "/users/",
        vec![(401, r#"{"message":"nope"}"#.into())],
    )]);
    let http = HttpClient::new().with_base_url(&s.base);
    let err = OracleAdapter
        .check_token(&http, &token())
        .await
        .unwrap_err();
    let key_line = KEY_PKCS8.lines().nth(3).unwrap();
    assert!(!err.to_string().contains(key_line));
    for r in s.seen() {
        assert!(!r.path.contains(key_line) && !r.body.contains(key_line));
        assert!(r.headers.values().all(|v| !v.contains(key_line)));
    }
}

// ——— friendly errors ———

#[test]
fn oracle_errors_say_what_to_do() {
    let e = oracle::friendly_error(401, "NotAuthenticated", "bad sig").to_string();
    assert!(
        e.contains("fingerprint") && e.contains("private key"),
        "{e}"
    );
    let e = oracle::friendly_error(404, "NotAuthorizedOrNotFound", "x").to_string();
    assert!(e.contains("administrator"), "{e}");
    let e = oracle::friendly_error(400, "LimitExceeded", "limit").to_string();
    assert!(
        e.contains("Always Free") && e.contains("smaller size"),
        "{e}"
    );
    let e = oracle::friendly_error(400, "InvalidParameter", "Shape VM.X is not valid").to_string();
    assert!(e.contains("home region"), "{e}");
    assert!(matches!(
        oracle::friendly_error(429, "TooManyRequests", "slow"),
        ProviderError::RateLimited
    ));
    // The capacity message must survive untouched: create() keys off it.
    let cap = oracle::friendly_error(500, "InternalError", "Out of host capacity.");
    assert!(oracle::is_capacity_error(&cap), "{cap:?}");
}

#[tokio::test]
async fn a_404_on_launch_explains_permissions_instead_of_not_found() {
    let mut script = existing_network();
    script.extend(compute_basics());
    script.push((
        "POST",
        "/instances",
        vec![(404, r#"{"code":"NotAuthorizedOrNotFound","message":"Authorization failed or requested resource not found."}"#.into())],
    ));
    let s = stub(script);
    let http = HttpClient::new().with_base_url(&s.base);
    let err = OracleAdapter
        .create(&http, &token(), &spec("a1-2-12"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("administrator"), "{err}");
}

// ——— preflight ———

#[test]
fn free_tier_usage_counts_live_instances_only() {
    let v = json!([
        {"shape":"VM.Standard.A1.Flex","lifecycleState":"RUNNING","shapeConfig":{"ocpus":1.0}},
        {"shape":"VM.Standard.A1.Flex","lifecycleState":"TERMINATED","shapeConfig":{"ocpus":4.0}},
        {"shape":"VM.Standard.E2.1.Micro","lifecycleState":"RUNNING"},
        {"shape":"VM.Standard.E4.Flex","lifecycleState":"RUNNING"}
    ]);
    assert_eq!(oracle::free_tier_usage(&v), (1.0, 1));
}

fn preflight_script() -> Script {
    let mut s: Script = vec![
        (
            "GET",
            "/users/",
            vec![ok(json!({"id": USER, "name": "ada@example.com"}))],
        ),
        (
            "GET",
            "/instances?",
            vec![ok(
                json!([{"shape":"VM.Standard.A1.Flex","lifecycleState":"RUNNING","shapeConfig":{"ocpus":1.0}}]),
            )],
        ),
        ("GET", "/vcns?", vec![ok(json!([]))]),
    ];
    s.extend(compute_basics());
    s
}

#[tokio::test]
async fn preflight_reports_each_requirement_and_changes_nothing() {
    let s = stub(preflight_script());
    let http = HttpClient::new().with_base_url(&s.base);
    let items = OracleAdapter.preflight(&http, &token()).await.unwrap();
    let get = |label: &str| {
        items
            .iter()
            .find(|i| i.label == label)
            .unwrap_or_else(|| panic!("{label}: {items:?}"))
    };
    assert!(
        get("Signed in to Oracle").ok
            && get("Signed in to Oracle")
                .detail
                .contains("ada@example.com")
    );
    assert!(get("Availability zones").detail.contains("3 zone"));
    assert!(get("Ubuntu image for ARM").ok && get("Ubuntu image for AMD Micro").ok);
    assert!(get("Free-tier room").ok && get("Free-tier room").detail.contains("1 of 2 ARM"));
    assert!(get("Network").ok && get("Network").detail.contains("created"));
    assert!(
        s.seen().iter().all(|r| r.method == "GET"),
        "preflight must be read-only"
    );
}

#[tokio::test]
async fn preflight_flags_a_full_free_tier_and_missing_images() {
    let s = stub(vec![
        ("GET", "/users/", vec![ok(json!({"name":"u"}))]),
        (
            "GET",
            "/availabilityDomains",
            vec![ok(json!([{"name":"AD-1"}]))],
        ),
        ("GET", "/images?", vec![ok(json!([]))]),
        (
            "GET",
            "/instances?",
            vec![ok(json!([
                {"shape":"VM.Standard.A1.Flex","lifecycleState":"RUNNING","shapeConfig":{"ocpus":2.0}},
                {"shape":"VM.Standard.E2.1.Micro","lifecycleState":"RUNNING"},
                {"shape":"VM.Standard.E2.1.Micro","lifecycleState":"RUNNING"}
            ]))],
        ),
        ("GET", "/vcns?", vec![ok(json!([{"id":"v"}]))]),
    ]);
    let http = HttpClient::new().with_base_url(&s.base);
    let items = OracleAdapter.preflight(&http, &token()).await.unwrap();
    let get = |label: &str| items.iter().find(|i| i.label == label).unwrap();
    assert!(!get("Ubuntu image for ARM").ok);
    assert!(
        !get("Free-tier room").ok,
        "2/2 ARM cores and 2/2 Micro leaves no room"
    );
    assert!(get("Network").detail.contains("ready"));
}

#[tokio::test]
async fn preflight_stops_early_when_credentials_do_not_work() {
    let s = stub(vec![(
        "GET",
        "/users/",
        vec![(401, r#"{"message":"bad"}"#.into())],
    )]);
    let http = HttpClient::new().with_base_url(&s.base);
    let items = OracleAdapter.preflight(&http, &token()).await.unwrap();
    assert_eq!(items.len(), 1);
    assert!(!items[0].ok && items[0].detail.contains("fingerprint"));

    let items = OracleAdapter
        .preflight(&http, &LinkedToken::new("junk"))
        .await
        .unwrap();
    assert_eq!(items.len(), 1);
    assert!(!items[0].ok);
}

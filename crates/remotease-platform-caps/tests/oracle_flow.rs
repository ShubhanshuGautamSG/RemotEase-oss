//! Oracle Cloud through the real capability stack: the pasted OCI config +
//! private key is sealed by `provider.link`, resolved host-side, and used by
//! the real `OracleAdapter` to sign requests against a scripted local stub
//! of the OCI API. Proves the wiring the adapter's own tests cannot: the
//! multi-line secret survives the sealed store intact, never lands on disk
//! in the clear, and drives link → check → create → status end to end.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_providers::{AdapterRegistry, HttpClient, OracleAdapter, ProviderAdapter, catalog};
use remotease_registry::{Actor, CapabilityError, JobRun, NoopJobs, Registry, StepStatus};
use remotease_secrets::SecretStore;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

const KEY: &str = include_str!("../../remotease-providers/tests/fixtures/oci_test_key_pkcs8.pem");
const TENANCY: &str = "ocid1.tenancy.oc1..aaaatenancy";
const USER: &str = "ocid1.user.oc1..aaaauser";
const FP: &str = "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99";

fn paste() -> String {
    format!(
        "[DEFAULT]\nuser={USER}\nfingerprint={FP}\ntenancy={TENANCY}\nregion=us-ashburn-1\n\n{KEY}"
    )
}

// ——— stub OCI ———

type Script = Vec<(&'static str, &'static str, Vec<(u16, String)>)>;

struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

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
            let mut len = 0usize;
            let mut signed = false;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
                let lower = h.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
                if lower.starts_with("authorization: signature version=\"1\"") {
                    signed = true;
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            log.lock().unwrap().push((
                format!("{method} {path}"),
                if signed {
                    "signed".into()
                } else {
                    "UNSIGNED".into()
                },
            ));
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
            let resp = format!(
                "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                reply.0,
                reply.1.len(),
                reply.1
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

fn oci_script() -> Script {
    vec![
        (
            "GET",
            "/users/",
            vec![ok(json!({"id": USER, "name": "ada@example.com"}))],
        ),
        (
            "GET",
            "/availabilityDomains",
            vec![ok(json!([{"name":"AD-1"}]))],
        ),
        ("GET", "/images?", vec![ok(json!([{"id":"img-ubuntu"}]))]),
        ("GET", "/instances?", vec![ok(json!([]))]),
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
        (
            "POST",
            "/instances",
            vec![ok(json!({"id":"inst1","lifecycleState":"PROVISIONING"}))],
        ),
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
            vec![ok(json!({"publicIp":"203.0.113.77"}))],
        ),
    ]
}

// ——— harness ———

struct Harness {
    dir: TempDir,
    registry: Registry,
    stub: Stub,
}

async fn harness() -> Harness {
    let dir = tempdir().unwrap();
    let inventory = Inventory::open(&dir.path().join("remotease.db"))
        .await
        .unwrap();
    let secrets = Arc::new(
        SecretStore::open(
            &dir.path().join("secrets"),
            &SecretString::from("pw".to_owned()),
        )
        .unwrap(),
    );
    let registry = Registry::new(inventory, secrets, Arc::new(NoopJobs));
    let stub = stub(oci_script());
    let http = Arc::new(HttpClient::new().with_base_url(&stub.base));
    let adapters =
        AdapterRegistry::with_adapters(vec![Arc::new(OracleAdapter) as Arc<dyn ProviderAdapter>]);
    for cap in remotease_platform_caps::provider_capabilities_with_http(Arc::new(adapters), http) {
        registry.register(cap);
    }
    Harness {
        dir,
        registry,
        stub,
    }
}

async fn invoke(h: &Harness, name: &str, input: Value) -> Result<Value, CapabilityError> {
    h.registry.invoke(Actor::Human, name, input).await
}

struct GatedJob;

#[async_trait]
impl JobRun for GatedJob {
    async fn checkpoint(&self, _s: &str) -> Result<(), CapabilityError> {
        Ok(())
    }
    async fn log(&self, _l: &str) -> Result<(), CapabilityError> {
        Ok(())
    }
    async fn step(&self, _name: &str, _status: StepStatus) -> Result<(), CapabilityError> {
        Ok(())
    }
    fn gate_passed(&self) -> bool {
        true
    }
}

fn assert_absent_on_disk(dir: &std::path::Path, needle: &str) {
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        for entry in std::fs::read_dir(&p).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                    "secret material found at rest in {}",
                    path.display()
                );
            }
        }
    }
}

// ——— tests ———

#[tokio::test]
async fn paste_to_running_server_through_the_real_capability_stack() {
    let h = harness().await;

    // Link: the multi-line paste is sealed, then proven against Oracle.
    let linked = invoke(
        &h,
        "provider.link",
        json!({ "provider": "oracle", "token": paste() }),
    )
    .await
    .unwrap();
    assert_eq!(linked["token_check"], json!("ok"));
    // A key line (and the OCIDs' key material) never reach disk in the clear.
    let key_line = KEY.lines().nth(3).unwrap();
    assert_absent_on_disk(h.dir.path(), key_line);

    let list = invoke(&h, "provider.list", json!({})).await.unwrap();
    let oracle = list
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "oracle")
        .unwrap();
    assert_eq!(oracle["linked"], json!(true));

    // The free plans are offered at $0. `stale` depends on today's date
    // against the catalog's `verified_at`, so expect what that rule says;
    // pinning `false` here fails once the stamp passes the TTL.
    let verified_at = OracleAdapter.catalog_verified_at();
    assert!(verified_at.is_some(), "the oracle catalog is stamped");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let stale = catalog::is_stale(verified_at, now);
    let plans = invoke(&h, "provider.plans", json!({ "provider": "oracle" }))
        .await
        .unwrap();
    let plans = plans["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 3);
    assert!(
        plans
            .iter()
            .all(|p| p["price_monthly_usd"] == json!(0.0) && p["stale"] == json!(stale))
    );

    // Preflight: every check passes and nothing is created.
    let pre = invoke(&h, "provider.preflight", json!({ "provider": "oracle" }))
        .await
        .unwrap();
    assert_eq!(pre["ok"], json!(true), "{pre}");

    // Create (as an approved job would), then watch it come up.
    let made = h
        .registry
        .invoke_scoped(
            Actor::Human,
            Some(Arc::new(GatedJob)),
            "provider.create",
            json!({
                "provider": "oracle", "plan_id": "a1-2-12", "region": "home",
                "name": "free-1", "ssh_pubkey": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAItest dev@box"
            }),
        )
        .await
        .unwrap();
    assert_eq!(made["server_id"], json!("inst1"));

    let first = invoke(
        &h,
        "provider.status",
        json!({ "provider": "oracle", "server_id": "inst1" }),
    )
    .await
    .unwrap();
    assert_eq!(first["status"], json!("pending"));
    let second = invoke(
        &h,
        "provider.status",
        json!({ "provider": "oracle", "server_id": "inst1" }),
    )
    .await
    .unwrap();
    assert_eq!(second, json!({ "status": "active", "ip": "203.0.113.77" }));

    // Every request to "Oracle" carried a signature.
    let seen = h.stub.seen.lock().unwrap().clone();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|(_, s)| s == "signed"), "{seen:?}");
    assert!(
        seen.iter()
            .any(|(r, _)| r.starts_with("POST ") && r.contains("/instances"))
    );
}

#[tokio::test]
async fn a_bad_paste_is_refused_and_nothing_is_stored() {
    let h = harness().await;
    let err = invoke(
        &h,
        "provider.link",
        json!({ "provider": "oracle", "token": "hello" }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("Oracle credentials"), "{err}");
    assert!(
        h.stub.seen.lock().unwrap().is_empty(),
        "no call is made for an unreadable paste"
    );
    let list = invoke(&h, "provider.list", json!({})).await.unwrap();
    let oracle = list
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "oracle")
        .unwrap();
    assert_eq!(oracle["linked"], json!(false));
}

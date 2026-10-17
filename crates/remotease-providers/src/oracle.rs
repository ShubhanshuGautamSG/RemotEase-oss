//! Oracle Cloud (OCI) adapter — Always Free compute.
//!
//! Unlike the bearer-token providers, OCI authenticates every request with
//! an RSA-SHA256 HTTP signature (draft-cavage, "Signature Version 1"). The
//! "token" the marketplace stores for this provider is therefore the text
//! the OCI Console shows after *Add API key*: the configuration-file
//! preview (`user`, `fingerprint`, `tenancy`, `region`) followed by the
//! private key PEM, pasted as one block — see [`parse_credentials`]. It is
//! sealed like any other provider token and only ever used here, to sign
//! requests.
//!
//! What `create` does for you (so a first server is one click):
//! 1. picks the newest Ubuntu image for the plan's shape,
//! 2. finds or creates a small public network (`remotease-vcn` with an
//!    internet gateway, a default route and a subnet — the VCN's default
//!    security list already admits SSH),
//! 3. launches the instance, trying every availability domain because the
//!    Always Free shapes are often "out of host capacity" in just one,
//! 4. injects cloud-init that keeps root key login enabled, the same way
//!    every other Remotease provider box is reached.
//!
//! Always Free resources only exist in the tenancy's *home region*, so the
//! catalog has a single pseudo-region, `home`, which means "the region in
//! the pasted configuration".
//!
//! Every network call is a thin wrapper around pure `parse_*`/`build_*`
//! functions so the mapping is covered by tests without HTTP.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use reqwest::Method;
use ring::{rand::SystemRandom, rsa::KeyPair, signature};
use serde_json::{Value, json};

use crate::catalog::Catalog;
use crate::{
    CreateSpec, CreatedServer, HttpClient, LinkedToken, PreflightItem, ProviderAdapter,
    ProviderError, ProviderPlan, ProviderRegion, ServerStatus,
};

const API_VERSION: &str = "20160918";
const VCN_NAME: &str = "remotease-vcn";
const SUBNET_NAME: &str = "remotease-subnet";
const GATEWAY_NAME: &str = "remotease-igw";

/// Ubuntu LTS used for every plan — Oracle publishes aarch64 and x86_64
/// builds under the same name, so the shape selects the right one.
const UBUNTU_OS: &str = "Canonical Ubuntu";
const UBUNTU_VERSION: &str = "24.04";

/// How long a freshly created network resource may take to turn
/// `AVAILABLE` before we give up (seconds).
const AVAILABLE_TIMEOUT_SECS: u64 = 60;

/// Cloud-init: keep root key login (Remotease reaches provider boxes as
/// `root`, key-only) — Oracle's Ubuntu images otherwise prefix root's key
/// with a "log in as ubuntu" refusal.
const USER_DATA: &str = "#cloud-config\ndisable_root: false\nssh_pwauth: false\n";

pub struct OracleAdapter;

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../catalog/oracle.json"))
        .expect("bundled oracle catalog parses")
});

// ——— credentials ———————————————————————————————————————————————————

/// The parsed paste: identity plus the private key, ready to sign.
pub struct Credentials {
    pub tenancy: String,
    pub user: String,
    pub fingerprint: String,
    pub region: String,
    key: KeyPair,
}

impl Credentials {
    fn key_id(&self) -> String {
        format!("{}/{}/{}", self.tenancy, self.user, self.fingerprint)
    }
}

/// Read the pasted block: `key=value` lines (the Console's config preview;
/// `[DEFAULT]`, comments and `key_file=` are ignored) plus a PEM private
/// key. Errors are user-facing and never echo secret material.
pub fn parse_credentials(raw: &str) -> Result<Credentials, String> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut pem = String::new();
    let mut in_pem = false;
    for line in raw.lines() {
        let line = line.trim();
        if line.starts_with("-----BEGIN") {
            in_pem = true;
        }
        if in_pem {
            pem.push_str(line);
            pem.push('\n');
            if line.starts_with("-----END") {
                in_pem = false;
            }
            continue;
        }
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            fields.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let field = |name: &str| {
        fields
            .get(name)
            .filter(|v| !v.is_empty())
            .cloned()
            .ok_or_else(|| format!("missing `{name}=` — paste the whole configuration preview"))
    };
    let tenancy = field("tenancy")?;
    let user = field("user")?;
    let fingerprint = field("fingerprint")?;
    let region = field("region")?;
    if !tenancy.starts_with("ocid1.tenancy.") {
        return Err("`tenancy` should start with ocid1.tenancy.".into());
    }
    if !user.starts_with("ocid1.user.") {
        return Err("`user` should start with ocid1.user.".into());
    }
    if !is_fingerprint(&fingerprint) {
        return Err("`fingerprint` should look like aa:bb:cc:… (16 hex pairs)".into());
    }
    if !is_region(&region) {
        return Err("`region` should look like us-ashburn-1".into());
    }
    if pem.is_empty() {
        return Err(
            "no private key found — paste the key block (-----BEGIN … PRIVATE KEY-----) \
                    below the configuration"
                .into(),
        );
    }
    let key = parse_private_key(&pem)?;
    Ok(Credentials {
        tenancy,
        user,
        fingerprint,
        region,
        key,
    })
}

fn is_fingerprint(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 16
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

fn is_region(s: &str) -> bool {
    let mut parts = s.split('-');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    !a.is_empty()
        && a.chars().all(|c| c.is_ascii_lowercase())
        && !b.is_empty()
        && b.chars().all(|c| c.is_ascii_lowercase())
        && !c.is_empty()
        && c.chars().all(|c| c.is_ascii_digit())
}

/// PKCS#8 (`BEGIN PRIVATE KEY`, what the Console generates) or PKCS#1
/// (`BEGIN RSA PRIVATE KEY`, what `openssl genrsa` emits).
fn parse_private_key(pem: &str) -> Result<KeyPair, String> {
    let first = pem.lines().next().unwrap_or_default();
    if first.contains("ENCRYPTED") {
        return Err(
            "the private key is passphrase-protected; generate a key without a passphrase \
                    (the Console's \"Add API key\" does this)"
                .into(),
        );
    }
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let der = B64
        .decode(body.trim())
        .map_err(|_| "the private key block is not valid base64".to_string())?;
    let parsed = if first.contains("RSA PRIVATE KEY") {
        KeyPair::from_der(&der)
    } else {
        KeyPair::from_pkcs8(&der)
    };
    parsed.map_err(|_| {
        "couldn't read the private key (need an RSA key, 2048 bits or more)".to_string()
    })
}

// ——— request signing ———————————————————————————————————————————————

/// RFC 7231 date: `Thu, 05 Jan 2014 21:31:40 GMT`.
pub fn http_date(unix_secs: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = unix_secs / 86_400;
    let rem = unix_secs % 86_400;
    // Civil-from-days (Howard Hinnant), valid for the whole u64 range we use.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        DAYS[(days % 7) as usize],
        day,
        MONTHS[(month - 1) as usize],
        year,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// The headers OCI wants on a signed request.
pub struct Signed {
    pub date: String,
    pub authorization: String,
    /// `Some` for requests with a body.
    pub content_sha256: Option<String>,
    pub content_length: Option<usize>,
}

/// Sign `method target` (path + query, exactly as sent) for `host`.
/// `body` is `Some` for POST/PUT: those also sign the body hash, type and
/// length (even when empty), per Oracle's rules.
pub fn sign(
    creds: &Credentials,
    method: &Method,
    target: &str,
    host: &str,
    date: &str,
    body: Option<&[u8]>,
) -> Result<Signed, ProviderError> {
    let request_target = format!("{} {}", method.as_str().to_ascii_lowercase(), target);
    let (headers, signing_string, sha, len) = match body {
        None => (
            "(request-target) host date",
            format!("(request-target): {request_target}\nhost: {host}\ndate: {date}"),
            None,
            None,
        ),
        Some(b) => {
            let sha = B64.encode(ring::digest::digest(&ring::digest::SHA256, b));
            (
                "(request-target) host date x-content-sha256 content-type content-length",
                format!(
                    "(request-target): {request_target}\nhost: {host}\ndate: {date}\n\
                     x-content-sha256: {sha}\ncontent-type: application/json\n\
                     content-length: {}",
                    b.len()
                ),
                Some(sha),
                Some(b.len()),
            )
        }
    };
    let mut sig = vec![0u8; creds.key.public().modulus_len()];
    creds
        .key
        .sign(
            &signature::RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            signing_string.as_bytes(),
            &mut sig,
        )
        .map_err(|_| ProviderError::transport("could not sign the request with the private key"))?;
    Ok(Signed {
        date: date.to_owned(),
        authorization: format!(
            "Signature version=\"1\",keyId=\"{}\",algorithm=\"rsa-sha256\",headers=\"{headers}\",\
             signature=\"{}\"",
            creds.key_id(),
            B64.encode(sig)
        ),
        content_sha256: sha,
        content_length: len,
    })
}

// ——— plans ———————————————————————————————————————————————————————

/// What a catalog plan id launches.
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    pub name: &'static str,
    /// `Some((ocpus, memory_gb))` for flexible shapes.
    pub config: Option<(f32, f32)>,
    pub boot_gb: u32,
}

pub fn shape_for_plan(plan_id: &str) -> Option<Shape> {
    Some(match plan_id {
        "a1-2-12" => Shape {
            name: "VM.Standard.A1.Flex",
            config: Some((2.0, 12.0)),
            boot_gb: 100,
        },
        "a1-1-6" => Shape {
            name: "VM.Standard.A1.Flex",
            config: Some((1.0, 6.0)),
            boot_gb: 50,
        },
        "e2-micro" => Shape {
            name: "VM.Standard.E2.1.Micro",
            config: None,
            boot_gb: 50,
        },
        _ => return None,
    })
}

// ——— pure builders / parsers ——————————————————————————————————————

pub fn launch_body(
    spec: &CreateSpec,
    shape: &Shape,
    compartment: &str,
    ad: &str,
    image_id: &str,
    subnet_id: &str,
) -> Value {
    let mut body = json!({
        "availabilityDomain": ad,
        "compartmentId": compartment,
        "displayName": spec.name,
        "shape": shape.name,
        "sourceDetails": {
            "sourceType": "image",
            "imageId": image_id,
            "bootVolumeSizeInGBs": shape.boot_gb,
        },
        "createVnicDetails": { "subnetId": subnet_id, "assignPublicIp": true },
        "metadata": {
            "ssh_authorized_keys": spec.ssh_pubkey,
            "user_data": B64.encode(USER_DATA),
        },
    });
    if let Some((ocpus, mem)) = shape.config {
        body["shapeConfig"] = json!({ "ocpus": ocpus, "memoryInGBs": mem });
    }
    body
}

/// `GET /availabilityDomains` → AD names, in the order OCI lists them.
pub fn parse_availability_domains(body: &Value) -> Vec<String> {
    body.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| d.get("name")?.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// First (newest, as requested) image id from `GET /images`.
pub fn parse_first_id(body: &Value) -> Option<String> {
    body.as_array()?
        .first()?
        .get("id")?
        .as_str()
        .map(str::to_owned)
}

/// Instance state → provisioning status. `RUNNING` still needs an IP,
/// which the caller supplies once the VNIC reports one.
pub fn parse_instance_state(body: &Value, public_ip: Option<&str>) -> ServerStatus {
    match body.get("lifecycleState").and_then(Value::as_str) {
        Some("RUNNING") => match public_ip {
            Some(ip) => ServerStatus::Active { ip: ip.to_owned() },
            None => ServerStatus::Pending,
        },
        Some("PROVISIONING" | "STARTING" | "CREATING_IMAGE" | "MOVING") | None => {
            ServerStatus::Pending
        }
        Some(other) => ServerStatus::Failed(format!("instance is {}", other.to_ascii_lowercase())),
    }
}

/// (ARM OCPUs, Micro instances) currently used by non-terminated instances.
pub fn free_tier_usage(instances: &Value) -> (f64, u32) {
    let mut arm = 0.0;
    let mut micro = 0;
    for i in instances.as_array().into_iter().flatten() {
        if matches!(
            i.get("lifecycleState").and_then(Value::as_str),
            Some("TERMINATED" | "TERMINATING")
        ) {
            continue;
        }
        match i.get("shape").and_then(Value::as_str) {
            Some("VM.Standard.A1.Flex") => {
                arm += i
                    .pointer("/shapeConfig/ocpus")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
            }
            Some("VM.Standard.E2.1.Micro") => micro += 1,
            _ => {}
        }
    }
    (arm, micro)
}

/// Is this launch failure the "no Always Free capacity right now" case
/// (worth trying the next availability domain)?
pub fn is_capacity_error(err: &ProviderError) -> bool {
    match err {
        ProviderError::Api { message, .. } => {
            let m = message.to_ascii_lowercase();
            m.contains("out of host capacity") || m.contains("out of capacity")
        }
        _ => false,
    }
}

fn no_capacity(tried: usize) -> ProviderError {
    ProviderError::api(
        500,
        format!(
            "Oracle has no free capacity for this shape right now (tried {tried} availability \
             domain(s)). This is common for the Always Free ARM shape — try again in a while, or \
             pick the AMD Micro plan."
        ),
    )
}

// ——— HTTP ————————————————————————————————————————————————————————

fn transport(err: reqwest::Error) -> ProviderError {
    // reqwest errors carry the URL, never headers — nothing secret here.
    ProviderError::transport(err.to_string())
}

#[derive(Clone, Copy)]
enum Api {
    Iaas,
    Identity,
}

fn base_for(api: Api, region: &str) -> String {
    match api {
        Api::Iaas => format!("https://iaas.{region}.oraclecloud.com"),
        Api::Identity => format!("https://identity.{region}.oraclecloud.com"),
    }
}

fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One signed request. `path` starts after the version, e.g. `/instances`.
/// An empty success body (204) is `Value::Null`.
async fn call(
    http: &HttpClient,
    creds: &Credentials,
    token: &LinkedToken,
    api: Api,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, ProviderError> {
    let target = format!("/{API_VERSION}{path}");
    let url = http.url(&base_for(api, &creds.region), &target);
    let parsed =
        reqwest::Url::parse(&url).map_err(|_| ProviderError::transport("bad provider URL"))?;
    let host = match (parsed.host_str(), parsed.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_owned(),
        _ => return Err(ProviderError::transport("bad provider URL")),
    };
    let date = http_date(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    );
    let payload = match (&method, body) {
        (&Method::POST | &Method::PUT, b) => {
            Some(serde_json::to_vec(b.unwrap_or(&json!({}))).unwrap_or_default())
        }
        _ => None,
    };
    let signed = sign(creds, &method, &target, &host, &date, payload.as_deref())?;
    let mut req = http
        .raw()
        .request(method, &url)
        .header("date", &signed.date)
        .header("authorization", &signed.authorization);
    if let Some(p) = payload {
        req = req
            .header("content-type", "application/json")
            .header(
                "x-content-sha256",
                signed.content_sha256.unwrap_or_default(),
            )
            .header("content-length", signed.content_length.unwrap_or(0))
            .body(p);
    }
    let response = req.send().await.map_err(transport)?;
    if !response.status().is_success() {
        return Err(oracle_error(response, token).await);
    }
    let status = response.status().as_u16();
    let bytes = response.bytes().await.map_err(transport)?;
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ProviderError::api(status, "response was not valid JSON"))
}

/// Turn an Oracle error reply into something a first-time user can act on.
/// Oracle's own `code`/`message` are kept (bounded, with the pasted
/// credentials redacted) — capacity detection depends on the message.
async fn oracle_error(response: reqwest::Response, token: &LinkedToken) -> ProviderError {
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let code = v.get("code").and_then(Value::as_str).unwrap_or("");
    let mut message = v
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HTTP {status}"));
    let secret = token.expose();
    if !secret.is_empty() {
        message = message.replace(secret, "[redacted]");
    }
    friendly_error(status, code, &message)
}

/// Pure mapping, exercised by tests.
pub fn friendly_error(status: u16, code: &str, message: &str) -> ProviderError {
    match (status, code) {
        (401, _) => ProviderError::unauthorized(format!(
            "Oracle did not accept the signature. Check that the fingerprint, user and tenancy \
             are from the same API key you added, and that you chose that key's private key file \
             ({message})"
        )),
        (404, _) | (_, "NotAuthorizedOrNotFound") => ProviderError::api(
            404,
            format!(
                "Oracle says the resource is missing or this user may not use it. If your account \
                 is brand new, wait a few minutes after signup; otherwise make sure the user is \
                 an administrator of the tenancy ({message})"
            ),
        ),
        (429, _) => ProviderError::RateLimited,
        (_, "LimitExceeded") | (_, "QuotaExceeded") => ProviderError::api(
            status,
            format!(
                "You have reached an Oracle limit for this size — Always Free allows 2 ARM cores \
                 and 12 GB in total, plus 2 Micro servers. Delete an unused one or pick a \
                 smaller size ({message})"
            ),
        ),
        (400, "InvalidParameter") if message.to_ascii_lowercase().contains("shape") => {
            ProviderError::api(
                status,
                format!("Oracle does not offer this shape in your home region ({message})"),
            )
        }
        _ => ProviderError::api(status, message),
    }
}

fn creds_for(token: &LinkedToken) -> Result<Credentials, ProviderError> {
    parse_credentials(token.expose())
        .map_err(|m| ProviderError::unauthorized(format!("Oracle credentials: {m}")))
}

fn id_of(v: &Value, what: &str) -> Result<String, ProviderError> {
    v.get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ProviderError::api(502, format!("Oracle reply is missing the {what} id")))
}

/// Poll `GET path` until `lifecycleState == AVAILABLE`.
async fn wait_available(
    http: &HttpClient,
    creds: &Credentials,
    token: &LinkedToken,
    path: &str,
) -> Result<(), ProviderError> {
    for _ in 0..AVAILABLE_TIMEOUT_SECS {
        let v = call(http, creds, token, Api::Iaas, Method::GET, path, None).await?;
        if v.get("lifecycleState").and_then(Value::as_str) == Some("AVAILABLE") {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Err(ProviderError::api(
        504,
        "Oracle network resource did not become available in time",
    ))
}

async fn iaas_get(
    http: &HttpClient,
    creds: &Credentials,
    token: &LinkedToken,
    path: String,
) -> Result<Value, ProviderError> {
    call(http, creds, token, Api::Iaas, Method::GET, &path, None).await
}

/// Find or create the VCN + internet gateway + default route + subnet and
/// return the subnet id. Safe to run repeatedly: everything is looked up
/// by the `remotease-*` names first.
async fn ensure_subnet(
    http: &HttpClient,
    creds: &Credentials,
    token: &LinkedToken,
) -> Result<String, ProviderError> {
    let c = urlenc(&creds.tenancy);

    // VCN
    let vcns = iaas_get(
        http,
        creds,
        token,
        format!("/vcns?compartmentId={c}&displayName={VCN_NAME}"),
    )
    .await?;
    let vcn = match vcns.as_array().and_then(|a| {
        a.iter()
            .find(|v| v.get("lifecycleState").and_then(Value::as_str) == Some("AVAILABLE"))
    }) {
        Some(v) => v.clone(),
        None => {
            let created = call(
                http,
                creds,
                token,
                Api::Iaas,
                Method::POST,
                "/vcns",
                Some(&json!({
                    "compartmentId": creds.tenancy,
                    "cidrBlock": "10.0.0.0/16",
                    "displayName": VCN_NAME,
                })),
            )
            .await?;
            wait_available(
                http,
                creds,
                token,
                &format!("/vcns/{}", id_of(&created, "vcn")?),
            )
            .await?;
            created
        }
    };
    let vcn_id = id_of(&vcn, "vcn")?;

    // Internet gateway
    let igws = iaas_get(
        http,
        creds,
        token,
        format!(
            "/internetGateways?compartmentId={c}&vcnId={}",
            urlenc(&vcn_id)
        ),
    )
    .await?;
    let igw_id = match igws.as_array().and_then(|a| a.first()) {
        Some(g) => id_of(g, "internet gateway")?,
        None => id_of(
            &call(
                http,
                creds,
                token,
                Api::Iaas,
                Method::POST,
                "/internetGateways",
                Some(&json!({
                    "compartmentId": creds.tenancy,
                    "vcnId": vcn_id,
                    "isEnabled": true,
                    "displayName": GATEWAY_NAME,
                })),
            )
            .await?,
            "internet gateway",
        )?,
    };

    // Default route table → internet gateway
    let rt_id = vcn
        .get("defaultRouteTableId")
        .and_then(Value::as_str)
        .ok_or_else(|| ProviderError::api(502, "Oracle reply is missing the route table id"))?
        .to_owned();
    let rt = iaas_get(
        http,
        creds,
        token,
        format!("/routeTables/{}", urlenc(&rt_id)),
    )
    .await?;
    let routed = rt
        .get("routeRules")
        .and_then(Value::as_array)
        .is_some_and(|r| {
            r.iter()
                .any(|x| x.get("networkEntityId").and_then(Value::as_str) == Some(&igw_id))
        });
    if !routed {
        call(
            http,
            creds,
            token,
            Api::Iaas,
            Method::PUT,
            &format!("/routeTables/{}", urlenc(&rt_id)),
            Some(&json!({ "routeRules": [{
                "destination": "0.0.0.0/0",
                "destinationType": "CIDR_BLOCK",
                "networkEntityId": igw_id,
            }]})),
        )
        .await?;
    }

    // Subnet
    let subnets = iaas_get(
        http,
        creds,
        token,
        format!(
            "/subnets?compartmentId={c}&vcnId={}&displayName={SUBNET_NAME}",
            urlenc(&vcn_id)
        ),
    )
    .await?;
    let subnet_id = match subnets.as_array().and_then(|a| a.first()) {
        Some(s) => id_of(s, "subnet")?,
        None => {
            let created = call(
                http,
                creds,
                token,
                Api::Iaas,
                Method::POST,
                "/subnets",
                Some(&json!({
                    "compartmentId": creds.tenancy,
                    "vcnId": vcn_id,
                    "cidrBlock": "10.0.0.0/24",
                    "displayName": SUBNET_NAME,
                    "routeTableId": rt_id,
                    "prohibitPublicIpOnVnic": false,
                })),
            )
            .await?;
            let id = id_of(&created, "subnet")?;
            wait_available(http, creds, token, &format!("/subnets/{}", urlenc(&id))).await?;
            id
        }
    };
    Ok(subnet_id)
}

#[async_trait]
impl ProviderAdapter for OracleAdapter {
    fn id(&self) -> &'static str {
        "oracle"
    }

    fn name(&self) -> &'static str {
        "Oracle Cloud (Always Free)"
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

    /// One signed read: `GET /users/{user}` — proves the key, fingerprint,
    /// tenancy and user line up, without touching any resource.
    async fn check_token(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<(), ProviderError> {
        let creds = creds_for(token)?;
        call(
            http,
            &creds,
            token,
            Api::Identity,
            Method::GET,
            &format!("/users/{}", urlenc(&creds.user)),
            None,
        )
        .await
        .map(|_| ())
    }

    /// Read-only: proves the credentials, then looks at what a first
    /// order needs (zones, Ubuntu images for both shapes, free-tier usage,
    /// existing network). Each finding is an item so one failure doesn't
    /// hide the rest.
    async fn preflight(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
    ) -> Result<Vec<PreflightItem>, ProviderError> {
        let creds = match parse_credentials(token.expose()) {
            Ok(c) => c,
            Err(m) => return Ok(vec![PreflightItem::new("Credentials", false, m)]),
        };
        let mut items = Vec::new();
        match call(
            http,
            &creds,
            token,
            Api::Identity,
            Method::GET,
            &format!("/users/{}", urlenc(&creds.user)),
            None,
        )
        .await
        {
            Ok(u) => {
                let who = u.get("name").and_then(Value::as_str).unwrap_or("your user");
                items.push(PreflightItem::new(
                    "Signed in to Oracle",
                    true,
                    format!("as {who}, home region {}", creds.region),
                ));
            }
            Err(e) => {
                // Without working credentials nothing else can be read.
                items.push(PreflightItem::new(
                    "Signed in to Oracle",
                    false,
                    e.to_string(),
                ));
                return Ok(items);
            }
        }
        let c = urlenc(&creds.tenancy);

        let ads = call(
            http,
            &creds,
            token,
            Api::Identity,
            Method::GET,
            &format!("/availabilityDomains?compartmentId={c}"),
            None,
        )
        .await
        .map(|v| parse_availability_domains(&v).len());
        items.push(match ads {
            Ok(n) if n > 0 => PreflightItem::new(
                "Availability zones",
                true,
                format!("{n} zone(s) — Remotease tries each when capacity is short"),
            ),
            Ok(_) => PreflightItem::new("Availability zones", false, "Oracle listed none"),
            Err(e) => PreflightItem::new("Availability zones", false, e.to_string()),
        });

        for (shape, label) in [
            ("VM.Standard.A1.Flex", "Ubuntu image for ARM"),
            ("VM.Standard.E2.1.Micro", "Ubuntu image for AMD Micro"),
        ] {
            let imgs = call(
                http,
                &creds,
                token,
                Api::Iaas,
                Method::GET,
                &format!(
                    "/images?compartmentId={c}&operatingSystem={}&operatingSystemVersion={UBUNTU_VERSION}\
                     &shape={}&sortBy=TIMECREATED&sortOrder=DESC&limit=1",
                    urlenc(UBUNTU_OS),
                    urlenc(shape)
                ),
                None,
            )
            .await;
            items.push(match imgs {
                Ok(v) if parse_first_id(&v).is_some() => {
                    PreflightItem::new(label, true, format!("Ubuntu {UBUNTU_VERSION} available"))
                }
                Ok(_) => PreflightItem::new(label, false, "not available in your home region"),
                Err(e) => PreflightItem::new(label, false, e.to_string()),
            });
        }

        match call(
            http,
            &creds,
            token,
            Api::Iaas,
            Method::GET,
            &format!("/instances?compartmentId={c}"),
            None,
        )
        .await
        {
            Ok(v) => {
                let (arm, micro) = free_tier_usage(&v);
                items.push(PreflightItem::new(
                    "Free-tier room",
                    arm < 2.0 || micro < 2,
                    format!("using {arm} of 2 ARM cores and {micro} of 2 Micro servers"),
                ));
            }
            Err(e) => items.push(PreflightItem::new("Free-tier room", false, e.to_string())),
        }

        let vcn = call(
            http,
            &creds,
            token,
            Api::Iaas,
            Method::GET,
            &format!("/vcns?compartmentId={c}&displayName={VCN_NAME}"),
            None,
        )
        .await;
        items.push(match vcn {
            Ok(v) if v.as_array().is_some_and(|a| !a.is_empty()) => {
                PreflightItem::new("Network", true, "remotease-vcn is ready")
            }
            Ok(_) => PreflightItem::new("Network", true, "will be created with your first server"),
            Err(e) => PreflightItem::new("Network", false, e.to_string()),
        });
        Ok(items)
    }

    /// Always Free plans are fixed and free; there is no price list to sync.
    async fn fetch_plans(
        &self,
        _http: &HttpClient,
        _token: &LinkedToken,
    ) -> Result<Vec<ProviderPlan>, ProviderError> {
        Ok(Vec::new())
    }

    async fn create(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        spec: &CreateSpec,
    ) -> Result<CreatedServer, ProviderError> {
        let creds = creds_for(token)?;
        if spec.region != "home" && spec.region != creds.region {
            return Err(ProviderError::api(
                400,
                format!(
                    "Always Free servers only work in your home region ({}); choose \"home\"",
                    creds.region
                ),
            ));
        }
        let shape = shape_for_plan(&spec.plan_id)
            .ok_or_else(|| ProviderError::api(400, format!("unknown plan {}", spec.plan_id)))?;

        let c = urlenc(&creds.tenancy);
        let ads = parse_availability_domains(
            &call(
                http,
                &creds,
                token,
                Api::Identity,
                Method::GET,
                &format!("/availabilityDomains?compartmentId={c}"),
                None,
            )
            .await?,
        );
        if ads.is_empty() {
            return Err(ProviderError::api(
                502,
                "Oracle listed no availability domains",
            ));
        }
        let images = call(
            http,
            &creds,
            token,
            Api::Iaas,
            Method::GET,
            &format!(
                "/images?compartmentId={c}&operatingSystem={}&operatingSystemVersion={UBUNTU_VERSION}\
                 &shape={}&sortBy=TIMECREATED&sortOrder=DESC",
                urlenc(UBUNTU_OS),
                urlenc(shape.name)
            ),
            None,
        )
        .await?;
        let image_id = parse_first_id(&images).ok_or_else(|| {
            ProviderError::api(
                404,
                format!(
                    "no Ubuntu {UBUNTU_VERSION} image for {} in your region",
                    shape.name
                ),
            )
        })?;
        let subnet_id = ensure_subnet(http, &creds, token).await?;

        let mut tried = 0;
        for ad in &ads {
            tried += 1;
            let body = launch_body(spec, &shape, &creds.tenancy, ad, &image_id, &subnet_id);
            match call(
                http,
                &creds,
                token,
                Api::Iaas,
                Method::POST,
                "/instances",
                Some(&body),
            )
            .await
            {
                Ok(v) => {
                    return Ok(CreatedServer {
                        server_id: id_of(&v, "instance")?,
                        ip: None,
                    });
                }
                Err(e) if is_capacity_error(&e) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(no_capacity(tried))
    }

    async fn status(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<ServerStatus, ProviderError> {
        let creds = creds_for(token)?;
        let inst = call(
            http,
            &creds,
            token,
            Api::Iaas,
            Method::GET,
            &format!("/instances/{}", urlenc(server_id)),
            None,
        )
        .await?;
        let mut ip = None;
        if inst.get("lifecycleState").and_then(Value::as_str) == Some("RUNNING") {
            let attachments = call(
                http,
                &creds,
                token,
                Api::Iaas,
                Method::GET,
                &format!(
                    "/vnicAttachments?compartmentId={}&instanceId={}",
                    urlenc(&creds.tenancy),
                    urlenc(server_id)
                ),
                None,
            )
            .await?;
            let vnic_id = attachments
                .as_array()
                .and_then(|a| {
                    a.iter().find(|v| {
                        v.get("lifecycleState").and_then(Value::as_str) == Some("ATTACHED")
                    })
                })
                .and_then(|v| v.get("vnicId")?.as_str().map(str::to_owned));
            if let Some(vnic_id) = vnic_id {
                let vnic = call(
                    http,
                    &creds,
                    token,
                    Api::Iaas,
                    Method::GET,
                    &format!("/vnics/{}", urlenc(&vnic_id)),
                    None,
                )
                .await?;
                ip = vnic
                    .get("publicIp")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
        Ok(parse_instance_state(&inst, ip.as_deref()))
    }

    async fn delete(
        &self,
        http: &HttpClient,
        token: &LinkedToken,
        server_id: &str,
    ) -> Result<(), ProviderError> {
        let creds = creds_for(token)?;
        call(
            http,
            &creds,
            token,
            Api::Iaas,
            Method::DELETE,
            &format!("/instances/{}?preserveBootVolume=false", urlenc(server_id)),
            None,
        )
        .await
        .map(|_| ())
    }
}

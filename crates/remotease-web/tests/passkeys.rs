//! Passkey-gated approval, end to end over the real router. A software
//! authenticator produces exactly what a browser sends, so every check in
//! the gate is exercised: enrolment policy, purpose- and job-bound
//! single-use challenges, and the approve route refusing the bearer token
//! alone once a passkey exists.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use ciborium::value::Value as Cbor;
use p256::ecdsa::{SigningKey, signature::Signer};
use remotease_inventory::Inventory;
use remotease_jobs::{JobId, JobState, Jobs};
use remotease_registry::{Actor, CallCtx, CapabilityError, JobHandler, JobMeta, JobRun, Registry};
use remotease_secrets::{SecretStore, SecretString};
use remotease_web::AppState;
use remotease_web::passkeys::PasskeyConfig;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const TOKEN: &str = "test-session-token";
const ORIGIN: &str = "http://localhost:7480";

/// Parks at its destructive `lockout` step until approved.
struct DangerJob;

#[async_trait]
impl JobHandler for DangerJob {
    async fn run(&self, _ctx: &CallCtx, job: &dyn JobRun) -> Result<Value, CapabilityError> {
        job.checkpoint("lockout").await?;
        Ok(json!({"done": true}))
    }
    fn destructive_steps(&self) -> Vec<String> {
        vec!["lockout".into()]
    }
}

async fn services(dir: &Path) -> (axum::Router, Jobs) {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let secrets_dir = dir.join("secrets");
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&secrets_dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    let secrets = Arc::new(secrets);
    let jobs = Jobs::new(inventory.clone(), secrets.clone(), dir.join("job-logs"));
    let registry = Registry::new(inventory, secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    let state =
        AppState::new(registry, jobs.clone(), TOKEN.into()).with_passkey_config(PasskeyConfig {
            rp_id: "localhost".into(),
            origins: vec![ORIGIN.into()],
        });
    (remotease_web::router(state), jobs)
}

async fn parked_job(jobs: &Jobs) -> JobId {
    let id = jobs
        .submit(
            Arc::new(DangerJob),
            JobMeta {
                capability: "test.danger".into(),
                input_hash: "0".repeat(64),
                actor: Actor::Agent("01SESSION".into()),
                requires_approval: true,
            },
        )
        .await
        .unwrap();
    for _ in 0..100 {
        if matches!(
            jobs.get(id).await.unwrap().state,
            JobState::AwaitingApproval { .. }
        ) {
            return id;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job never parked");
}

async fn call(app: &axum::Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(if body.is_null() {
                    Body::empty()
                } else {
                    Body::from(body.to_string())
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A software authenticator: what a browser + passkey would send.
struct SoftKey {
    signing: SigningKey,
    credential_id: Vec<u8>,
    counter: u32,
}

impl SoftKey {
    fn new(seed: u8) -> Self {
        Self {
            signing: SigningKey::from_slice(&[seed; 32]).unwrap(),
            credential_id: vec![seed; 16],
            counter: 0,
        }
    }

    fn cose_key(&self) -> Vec<u8> {
        let p = self.signing.verifying_key().to_sec1_point(false);
        let key = Cbor::Map(vec![
            (Cbor::Integer(1.into()), Cbor::Integer(2.into())),
            (Cbor::Integer(3.into()), Cbor::Integer((-7).into())),
            (Cbor::Integer((-1).into()), Cbor::Integer(1.into())),
            (
                Cbor::Integer((-2).into()),
                Cbor::Bytes(p.x().unwrap().to_vec()),
            ),
            (
                Cbor::Integer((-3).into()),
                Cbor::Bytes(p.y().unwrap().to_vec()),
            ),
        ]);
        let mut out = Vec::new();
        ciborium::ser::into_writer(&key, &mut out).unwrap();
        out
    }

    fn client_data(kind: &str, challenge_b64: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({"type": kind, "challenge": challenge_b64, "origin": ORIGIN}))
            .unwrap()
    }

    fn auth_data(&self, attested: bool) -> Vec<u8> {
        let mut d = Sha256::digest(b"localhost").to_vec();
        d.push(0x01 | 0x04 | if attested { 0x40 } else { 0 });
        d.extend_from_slice(&self.counter.to_be_bytes());
        if attested {
            d.extend_from_slice(&[0u8; 16]);
            d.extend_from_slice(&(self.credential_id.len() as u16).to_be_bytes());
            d.extend_from_slice(&self.credential_id);
            d.extend_from_slice(&self.cose_key());
        }
        d
    }

    /// Body for `POST /api/passkeys/register` (without step-up).
    fn registration(&self, options: &Value) -> Value {
        let challenge = options["publicKey"]["challenge"].as_str().unwrap();
        let att = Cbor::Map(vec![
            (Cbor::Text("fmt".into()), Cbor::Text("none".into())),
            (Cbor::Text("attStmt".into()), Cbor::Map(vec![])),
            (
                Cbor::Text("authData".into()),
                Cbor::Bytes(self.auth_data(true)),
            ),
        ]);
        let mut att_bytes = Vec::new();
        ciborium::ser::into_writer(&att, &mut att_bytes).unwrap();
        json!({
            "challenge_id": options["challenge_id"],
            "client_data_json": B64URL.encode(Self::client_data("webauthn.create", challenge)),
            "attestation_object": B64URL.encode(att_bytes),
        })
    }

    /// An `Assertion` answering request `options`.
    fn assertion(&mut self, options: &Value) -> Value {
        self.counter += 1;
        let challenge = options["publicKey"]["challenge"].as_str().unwrap();
        let cd = Self::client_data("webauthn.get", challenge);
        let ad = self.auth_data(false);
        let mut msg = ad.clone();
        msg.extend_from_slice(&Sha256::digest(&cd));
        let sig: p256::ecdsa::Signature = self.signing.sign(&msg);
        json!({
            "challenge_id": options["challenge_id"],
            "credential_id": B64URL.encode(&self.credential_id),
            "client_data_json": B64URL.encode(cd),
            "authenticator_data": B64URL.encode(ad),
            "signature": B64URL.encode(sig.to_der().as_bytes()),
        })
    }
}

async fn approve_options(app: &axum::Router, job: JobId) -> Value {
    let (s, v) = call(
        app,
        "POST",
        "/api/passkeys/assert/options",
        json!({"purpose": "approve", "job_id": job.0}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

#[tokio::test]
async fn without_a_passkey_approval_works_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let (app, jobs) = services(dir.path()).await;
    let (_, list) = call(&app, "GET", "/api/passkeys", Value::Null).await;
    assert_eq!(list["required"], false);
    let job = parked_job(&jobs).await;
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/jobs/{}/approve", job.0),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn once_enrolled_the_bearer_token_alone_cannot_approve() {
    let dir = tempfile::tempdir().unwrap();
    let (app, jobs) = services(dir.path()).await;
    let mut key = SoftKey::new(7);

    // Enrol (first passkey: trust on first use).
    let (_, opts) = call(
        &app,
        "POST",
        "/api/passkeys/register/options",
        json!({"label": "MacBook Touch ID"}),
    )
    .await;
    assert!(opts["step_up"].is_null());
    let (s, v) = call(
        &app,
        "POST",
        "/api/passkeys/register",
        key.registration(&opts),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["passkey"]["label"], "MacBook Touch ID");
    let (_, list) = call(&app, "GET", "/api/passkeys", Value::Null).await;
    assert_eq!(list["required"], true);

    // What a token-holding agent would do: refused.
    let job = parked_job(&jobs).await;
    let approve = format!("/api/jobs/{}/approve", job.0);
    let (s, v) = call(&app, "POST", &approve, Value::Null).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("passkey_required"))
    );
    assert!(matches!(
        jobs.get(job).await.unwrap().state,
        JobState::AwaitingApproval { .. }
    ));

    // A challenge minted for another job cannot approve this one.
    let other = approve_options(&app, JobId(job.0 + 1000)).await;
    let (s, v) = call(
        &app,
        "POST",
        &approve,
        json!({"assertion": key.assertion(&other)}),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("passkey_denied")),
        "{v}"
    );

    // The real thing: a passkey assertion bound to this job.
    let opts = approve_options(&app, job).await;
    let assertion = key.assertion(&opts);
    let (s, v) = call(
        &app,
        "POST",
        &approve,
        json!({"assertion": assertion.clone()}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // Replaying the same assertion fails: challenges are single-use.
    let job2 = parked_job(&jobs).await;
    let mut replay = assertion;
    replay["challenge_id"] = opts["challenge_id"].clone();
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/jobs/{}/approve", job2.0),
        json!({"assertion": replay}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_planted_software_key_cannot_be_enrolled_without_an_existing_passkey() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _jobs) = services(dir.path()).await;
    let mut owner = SoftKey::new(7);
    let (_, opts) = call(&app, "POST", "/api/passkeys/register/options", json!({})).await;
    call(
        &app,
        "POST",
        "/api/passkeys/register",
        owner.registration(&opts),
    )
    .await;

    // An agent with the token tries to add its own key.
    let attacker = SoftKey::new(66);
    let (_, opts) = call(
        &app,
        "POST",
        "/api/passkeys/register/options",
        json!({"label": "agent"}),
    )
    .await;
    assert!(
        opts["step_up"].is_object(),
        "step-up is offered once a passkey exists"
    );
    let (s, v) = call(
        &app,
        "POST",
        "/api/passkeys/register",
        attacker.registration(&opts),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("passkey_required"))
    );

    // ...and signing the step-up with its own key doesn't help either.
    let mut forged = attacker.registration(&opts);
    let mut fake = SoftKey::new(66);
    forged["step_up"] = fake.assertion(&opts["step_up"]);
    let (s, _) = call(&app, "POST", "/api/passkeys/register", forged).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // The owner can add a second key with step-up.
    let second = SoftKey::new(8);
    let (_, opts) = call(
        &app,
        "POST",
        "/api/passkeys/register/options",
        json!({"label": "YubiKey"}),
    )
    .await;
    let mut body = second.registration(&opts);
    body["step_up"] = owner.assertion(&opts["step_up"]);
    let (s, v) = call(&app, "POST", "/api/passkeys/register", body).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (_, list) = call(&app, "GET", "/api/passkeys", Value::Null).await;
    assert_eq!(list["passkeys"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn removing_a_passkey_needs_a_passkey() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _jobs) = services(dir.path()).await;
    let mut owner = SoftKey::new(7);
    let (_, opts) = call(&app, "POST", "/api/passkeys/register/options", json!({})).await;
    let (_, v) = call(
        &app,
        "POST",
        "/api/passkeys/register",
        owner.registration(&opts),
    )
    .await;
    let id = v["passkey"]["id"].as_i64().unwrap();

    // A challenge for something else (an approval) can't remove it.
    let (_, wrong) = call(
        &app,
        "POST",
        "/api/passkeys/assert/options",
        json!({"purpose": "approve", "job_id": 1}),
    )
    .await;
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/passkeys/{id}/remove"),
        owner.assertion(&wrong),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (_, opts) = call(
        &app,
        "POST",
        "/api/passkeys/assert/options",
        json!({"purpose": "remove", "passkey_id": id}),
    )
    .await;
    let (s, v) = call(
        &app,
        "POST",
        &format!("/api/passkeys/{id}/remove"),
        owner.assertion(&opts),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, list) = call(&app, "GET", "/api/passkeys", Value::Null).await;
    assert_eq!(list["required"], false);
}

#[tokio::test]
async fn passkey_routes_require_the_bearer_token() {
    let dir = tempfile::tempdir().unwrap();
    let (app, _jobs) = services(dir.path()).await;
    let res = app
        .oneshot(
            Request::builder()
                .uri("/api/passkeys")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

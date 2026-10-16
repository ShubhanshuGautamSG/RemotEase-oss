//! Passkey gate for destructive-job approval.
//!
//! Threat this closes: anything holding the operator's bearer token (an
//! agent CLI with its own shell can read `config.json`) could otherwise
//! call `POST /api/jobs/{id}/approve` and approve its own destructive job.
//! Once a passkey is enrolled, approval also needs a fresh WebAuthn
//! assertion over a single-use challenge bound to that job. The private
//! key never leaves the authenticator, so no file or token is enough.
//!
//! Enrolment policy: the first passkey is trust-on-first-use (until one
//! exists, approvals behave as before, and the UI says so). Every later
//! add or remove needs an assertion from an existing passkey, so an agent
//! cannot slip in its own software key afterwards.

// Helpers return the ready-made error `Response` so handlers can `?`/return
// it directly; these are cold paths, so the large Err variant is fine.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use rand::RngCore as _;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::webauthn::{self, COSE_EDDSA, COSE_ES256, StoredCredential};

const CHALLENGE_TTL: Duration = Duration::from_secs(120);
const MAX_PENDING: usize = 64;

/// Which origins and RP ID passkeys are bound to. WebAuthn does not allow
/// an IP address as RP ID, so the UI must be opened on `localhost`.
#[derive(Debug, Clone)]
pub struct PasskeyConfig {
    pub rp_id: String,
    pub origins: Vec<String>,
}

impl PasskeyConfig {
    pub fn for_port(port: u16) -> Self {
        let mut origins = vec![format!("http://localhost:{port}")];
        // The Vite dev server proxies the API; its pages are a valid origin.
        if let Ok(dev) = std::env::var("REMOTEASE_UI_DEV") {
            origins.push(dev.trim_end_matches('/').to_string());
        }
        Self {
            rp_id: "localhost".into(),
            origins,
        }
    }

    fn origin_ok(&self, origin: &str) -> bool {
        self.origins.iter().any(|o| o == origin)
    }
}

/// What a challenge may be used for. Checked on redemption, so an
/// approval challenge for job 7 can never approve job 8 or add a key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Purpose {
    Register,
    StepUp,
    Approve(i64),
    Remove(i64),
    RotateToken,
    Backup,
}

struct Pending {
    challenge: [u8; 32],
    purpose: Purpose,
    expires: Instant,
    /// Label carried from register/options to register.
    label: String,
}

#[derive(Default)]
pub struct ChallengeStore {
    pending: Mutex<HashMap<String, Pending>>,
}

impl ChallengeStore {
    fn issue(&self, purpose: Purpose, label: String) -> (String, [u8; 32]) {
        let mut challenge = [0u8; 32];
        rand::rng().fill_bytes(&mut challenge);
        let id = ulid::Ulid::new().to_string();
        let mut map = self.pending.lock().expect("challenge lock poisoned");
        let now = Instant::now();
        map.retain(|_, p| p.expires > now);
        if map.len() >= MAX_PENDING {
            // Oldest first; a burst of requests can't grow memory without bound.
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, p)| p.expires)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(
            id.clone(),
            Pending {
                challenge,
                purpose,
                expires: now + CHALLENGE_TTL,
                label,
            },
        );
        (id, challenge)
    }

    /// Single use: the challenge is removed whether or not it matches.
    fn redeem(&self, id: &str, purpose: &Purpose) -> Option<([u8; 32], String)> {
        let p = self
            .pending
            .lock()
            .expect("challenge lock poisoned")
            .remove(id)?;
        (p.expires > Instant::now() && &p.purpose == purpose).then_some((p.challenge, p.label))
    }
}

fn err(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({"code": code, "message": message.into()})),
    )
        .into_response()
}

fn b64(field: &'static str, v: &str) -> Result<Vec<u8>, Response> {
    B64URL.decode(v.trim_end_matches('=')).map_err(|_| {
        err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            format!("{field} is not base64url"),
        )
    })
}

/// A `navigator.credentials.get()` result, base64url-encoded by the UI.
#[derive(Debug, Deserialize)]
pub struct Assertion {
    pub challenge_id: String,
    pub credential_id: String,
    pub client_data_json: String,
    pub authenticator_data: String,
    pub signature: String,
}

async fn allow_credentials(state: &AppState) -> Result<Vec<Value>, Response> {
    let keys = state
        .registry
        .inventory()
        .passkeys()
        .list()
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    Ok(keys
        .iter()
        .map(|k| json!({"type": "public-key", "id": B64URL.encode(&k.credential_id)}))
        .collect())
}

async fn request_options(state: &AppState, purpose: Purpose) -> Result<Value, Response> {
    let (challenge_id, challenge) = state.passkey_challenges.issue(purpose, String::new());
    Ok(json!({
        "challenge_id": challenge_id,
        "publicKey": {
            "challenge": B64URL.encode(challenge),
            "rpId": state.passkey_config.rp_id,
            "allowCredentials": allow_credentials(state).await?,
            "userVerification": "required",
            "timeout": CHALLENGE_TTL.as_millis() as u64,
        }
    }))
}

/// Verify an assertion for `purpose`; on success the key's counter is
/// stored and its id returned.
async fn check_assertion(
    state: &AppState,
    a: &Assertion,
    purpose: Purpose,
) -> Result<i64, Response> {
    let denied = |m: String| err(StatusCode::FORBIDDEN, "passkey_denied", m);
    let (challenge, _) = state
        .passkey_challenges
        .redeem(&a.challenge_id, &purpose)
        .ok_or_else(|| {
            denied("challenge expired, already used, or for something else; try again".into())
        })?;
    let cred_id = b64("credential_id", &a.credential_id)?;
    let store = state.registry.inventory().passkeys();
    let key = store
        .by_credential_id(&cred_id)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?
        .ok_or_else(|| denied("unknown passkey".into()))?;
    let cfg = &state.passkey_config;
    let count = webauthn::verify_assertion(
        &cfg.rp_id,
        &|o| cfg.origin_ok(o),
        &challenge,
        &StoredCredential {
            cose_key: &key.cose_key,
            sign_count: key.sign_count,
        },
        &b64("client_data_json", &a.client_data_json)?,
        &b64("authenticator_data", &a.authenticator_data)?,
        &b64("signature", &a.signature)?,
    )
    .map_err(|e| denied(e.to_string()))?;
    store
        .record_use(key.id, count)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    Ok(key.id)
}

async fn enrolled(state: &AppState) -> Result<bool, Response> {
    state
        .registry
        .inventory()
        .passkeys()
        .count()
        .await
        .map(|n| n > 0)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))
}

/// The approve route's gate. `Ok(())` means approval may proceed.
pub(crate) async fn gate_approval(
    state: &AppState,
    job_id: i64,
    body: Option<&Assertion>,
) -> Result<(), Response> {
    if !enrolled(state).await? {
        return Ok(());
    }
    let Some(a) = body else {
        return Err(err(
            StatusCode::FORBIDDEN,
            "passkey_required",
            "approving destructive jobs needs your passkey; approve from the Jobs page in the browser",
        ));
    };
    check_assertion(state, a, Purpose::Approve(job_id))
        .await
        .map(|_| ())
}

/// The token-rotation route's gate (same shape as `gate_approval`).
pub(crate) async fn gate_rotation(
    state: &AppState,
    body: Option<&Assertion>,
) -> Result<(), Response> {
    if !enrolled(state).await? {
        return Ok(());
    }
    let Some(a) = body else {
        return Err(err(
            StatusCode::FORBIDDEN,
            "passkey_required",
            "rotating the session token needs your passkey; do it from the app in the browser",
        ));
    };
    check_assertion(state, a, Purpose::RotateToken)
        .await
        .map(|_| ())
}

/// The backup download's gate: the archive holds the whole inventory.
pub(crate) async fn gate_backup(
    state: &AppState,
    body: Option<&Assertion>,
) -> Result<(), Response> {
    if !enrolled(state).await? {
        return Ok(());
    }
    let Some(a) = body else {
        return Err(err(
            StatusCode::FORBIDDEN,
            "passkey_required",
            "downloading a backup needs your passkey; do it from the app in the browser",
        ));
    };
    check_assertion(state, a, Purpose::Backup).await.map(|_| ())
}

/// `GET /api/passkeys`
pub async fn list(State(state): State<AppState>) -> Response {
    match state.registry.inventory().passkeys().list().await {
        Ok(keys) => Json(json!({
            "required": !keys.is_empty(),
            "rp_id": state.passkey_config.rp_id,
            "origins": state.passkey_config.origins,
            "passkeys": keys,
        }))
        .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub struct RegisterOptionsBody {
    #[serde(default)]
    pub label: String,
}

/// `POST /api/passkeys/register/options`: creation options, plus a
/// step-up request when passkeys already exist.
pub async fn register_options(
    State(state): State<AppState>,
    Json(body): Json<RegisterOptionsBody>,
) -> Response {
    let step_up = match enrolled(&state).await {
        Ok(true) => match request_options(&state, Purpose::StepUp).await {
            Ok(v) => Some(v),
            Err(r) => return r,
        },
        Ok(false) => None,
        Err(r) => return r,
    };
    let exclude = match allow_credentials(&state).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (challenge_id, challenge) = state
        .passkey_challenges
        .issue(Purpose::Register, body.label);
    Json(json!({
        "challenge_id": challenge_id,
        "publicKey": {
            "challenge": B64URL.encode(challenge),
            "rp": {"id": state.passkey_config.rp_id, "name": "Remotease"},
            "user": {
                // One local operator; a fixed handle keeps one account per authenticator.
                "id": B64URL.encode(b"remotease-operator"),
                "name": "operator",
                "displayName": "Remotease operator",
            },
            "pubKeyCredParams": [
                {"type": "public-key", "alg": COSE_ES256},
                {"type": "public-key", "alg": COSE_EDDSA},
            ],
            "authenticatorSelection": {"residentKey": "preferred", "userVerification": "required"},
            "attestation": "none",
            "excludeCredentials": exclude,
            "timeout": CHALLENGE_TTL.as_millis() as u64,
        },
        "step_up": step_up,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct RegisterBody {
    pub challenge_id: String,
    pub client_data_json: String,
    pub attestation_object: String,
    /// Required once any passkey exists.
    pub step_up: Option<Assertion>,
}

/// `POST /api/passkeys/register`
pub async fn register(State(state): State<AppState>, Json(body): Json<RegisterBody>) -> Response {
    match enrolled(&state).await {
        Ok(true) => {
            let Some(a) = &body.step_up else {
                return err(
                    StatusCode::FORBIDDEN,
                    "passkey_required",
                    "adding another passkey needs one of your existing passkeys",
                );
            };
            if let Err(r) = check_assertion(&state, a, Purpose::StepUp).await {
                return r;
            }
        }
        Ok(false) => {}
        Err(r) => return r,
    }
    let Some((challenge, label)) = state
        .passkey_challenges
        .redeem(&body.challenge_id, &Purpose::Register)
    else {
        return err(
            StatusCode::FORBIDDEN,
            "passkey_denied",
            "registration challenge expired or already used",
        );
    };
    let (cd, att) = match (
        b64("client_data_json", &body.client_data_json),
        b64("attestation_object", &body.attestation_object),
    ) {
        (Ok(cd), Ok(att)) => (cd, att),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let cfg = &state.passkey_config;
    let cred = match webauthn::verify_registration(
        &cfg.rp_id,
        &|o| cfg.origin_ok(o),
        &challenge,
        &cd,
        &att,
    ) {
        Ok(c) => c,
        Err(e) => return err(StatusCode::FORBIDDEN, "passkey_denied", e.to_string()),
    };
    match state
        .registry
        .inventory()
        .passkeys()
        .add(
            &cred.credential_id,
            &cred.cose_key,
            cred.algorithm,
            cred.sign_count,
            &label,
        )
        .await
    {
        Ok(key) => (StatusCode::CREATED, Json(json!({"passkey": key}))).into_response(),
        Err(remotease_inventory::InventoryError::InvalidEntry(m)) => {
            err(StatusCode::CONFLICT, "conflict", m)
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "purpose", rename_all = "snake_case")]
pub enum AssertOptionsBody {
    Approve { job_id: i64 },
    Remove { passkey_id: i64 },
    RotateToken,
    Backup,
}

/// `POST /api/passkeys/assert/options`: a request challenge bound to one
/// job approval or one passkey removal.
pub async fn assert_options(
    State(state): State<AppState>,
    Json(body): Json<AssertOptionsBody>,
) -> Response {
    match enrolled(&state).await {
        Ok(false) => return err(StatusCode::CONFLICT, "conflict", "no passkey is enrolled"),
        Err(r) => return r,
        Ok(true) => {}
    }
    let purpose = match body {
        AssertOptionsBody::Approve { job_id } => Purpose::Approve(job_id),
        AssertOptionsBody::Remove { passkey_id } => Purpose::Remove(passkey_id),
        AssertOptionsBody::RotateToken => Purpose::RotateToken,
        AssertOptionsBody::Backup => Purpose::Backup,
    };
    match request_options(&state, purpose).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

/// `POST /api/passkeys/{id}/remove`: needs a passkey assertion. Removing
/// the last one turns the approval gate off again, which is why it is
/// itself gated.
pub async fn remove(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(a): Json<Assertion>,
) -> Response {
    if let Err(r) = check_assertion(&state, &a, Purpose::Remove(id)).await {
        return r;
    }
    match state.registry.inventory().passkeys().remove(id).await {
        Ok(true) => Json(json!({"ok": true})).into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, "not_found", format!("passkey {id}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

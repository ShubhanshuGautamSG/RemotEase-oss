//! `POST /api/token/rotate`: the old token and WS tickets die at once,
//! the new token works, and once a passkey exists the bearer token alone
//! cannot rotate (an agent must not be able to lock the human out).

use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use remotease_inventory::Inventory;
use remotease_jobs::Jobs;
use remotease_registry::Registry;
use remotease_secrets::{SecretStore, SecretString};
use remotease_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "test-session-token";

async fn state(dir: &Path) -> (AppState, Inventory) {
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
    let registry = Registry::new(inventory.clone(), secrets, Arc::new(jobs.detached()));
    jobs.attach_registry(registry.clone());
    (AppState::new(registry, jobs, TOKEN.to_string()), inventory)
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: &str,
) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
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

fn rotator(seen: Arc<Mutex<u32>>) -> remotease_web::TokenRotator {
    Arc::new(move || {
        let mut n = seen.lock().unwrap();
        *n += 1;
        Ok(format!("rotated-token-{n}"))
    })
}

#[tokio::test]
async fn rotation_replaces_the_token_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let (st, _) = state(dir.path()).await;
    let calls = Arc::new(Mutex::new(0));
    let app = remotease_web::router(st.with_token_rotator(rotator(calls.clone())));

    let (s, ticket) = call(&app, "POST", "/api/ws-ticket", TOKEN, "").await;
    assert_eq!(s, StatusCode::OK);
    assert!(ticket["ticket"].is_string());

    let (s, body) = call(&app, "POST", "/api/token/rotate", TOKEN, "").await;
    assert_eq!(s, StatusCode::OK);
    let new = body["token"].as_str().unwrap().to_owned();
    assert_eq!(new, "rotated-token-1");

    // Old token is dead, new one works.
    assert_eq!(
        call(&app, "GET", "/api/jobs", TOKEN, "").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&app, "GET", "/api/jobs", &new, "").await.0,
        StatusCode::OK
    );
    // The ticket minted under the old token is gone.
    let uri = format!("/ws/jobs/1?ticket={}", ticket["ticket"].as_str().unwrap());
    let res = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn without_a_rotator_the_route_is_501_and_the_token_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (st, _) = state(dir.path()).await;
    let app = remotease_web::router(st);
    assert_eq!(
        call(&app, "POST", "/api/token/rotate", TOKEN, "").await.0,
        StatusCode::NOT_IMPLEMENTED
    );
    assert_eq!(
        call(&app, "GET", "/api/jobs", TOKEN, "").await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn once_a_passkey_exists_the_bearer_token_alone_cannot_rotate() {
    let dir = tempfile::tempdir().unwrap();
    let (st, inv) = state(dir.path()).await;
    inv.passkeys()
        .add(b"cred", b"cose", -7, 0, "k")
        .await
        .unwrap();
    let calls = Arc::new(Mutex::new(0));
    let app = remotease_web::router(st.with_token_rotator(rotator(calls.clone())));

    let (s, body) = call(&app, "POST", "/api/token/rotate", TOKEN, "").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], json!("passkey_required"));
    assert_eq!(*calls.lock().unwrap(), 0, "nothing was rotated");
    assert_eq!(
        call(&app, "GET", "/api/jobs", TOKEN, "").await.0,
        StatusCode::OK
    );

    // A challenge issued for another purpose is not accepted.
    let (s, _) = call(
        &app,
        "POST",
        "/api/token/rotate",
        TOKEN,
        &json!({"assertion": {"challenge_id":"x","credential_id":"AA","client_data_json":"AA","authenticator_data":"AA","signature":"AA"}}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(*calls.lock().unwrap(), 0);
}

fn provider() -> remotease_web::BackupProvider {
    Arc::new(|| Box::pin(async { Ok(b"ARCHIVE".to_vec()) }))
}

#[tokio::test]
async fn backup_download_is_gated_by_passkey_and_501_without_provider() {
    let dir = tempfile::tempdir().unwrap();
    let (st, inv) = state(dir.path()).await;
    let app = remotease_web::router(st.clone());
    assert_eq!(
        call(&app, "POST", "/api/backup", TOKEN, "").await.0,
        StatusCode::NOT_IMPLEMENTED
    );

    let app = remotease_web::router(st.with_backup_provider(provider()));
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/backup")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "application/gzip");
    assert_eq!(
        axum::body::to_bytes(res.into_body(), 1024).await.unwrap(),
        "ARCHIVE"
    );

    // No token → no download.
    assert_eq!(
        call(&app, "POST", "/api/backup", "wrong", "").await.0,
        StatusCode::UNAUTHORIZED
    );

    // Passkey enrolled → the token alone is refused.
    inv.passkeys()
        .add(b"cred", b"cose", -7, 0, "k")
        .await
        .unwrap();
    let (s, body) = call(&app, "POST", "/api/backup", TOKEN, "").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], json!("passkey_required"));
}

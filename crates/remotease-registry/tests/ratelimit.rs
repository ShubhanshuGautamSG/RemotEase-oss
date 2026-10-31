//! Per-(actor, capability) token-bucket rate limiting inside the
//! registry: over-limit calls fail with `RateLimited` carrying a
//! `retry_after_ms` hint, and the UI's own cadence (page-load burst,
//! 500ms job polls) never trips the default 30rps/burst-60 limiter.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use remotease_inventory::Inventory;
use remotease_registry::{
    Actor, CallCtx, Capability, CapabilityError, CapabilityFlags, CapabilitySchema, NoopJobs,
    RateLimiter, Registry,
};
use remotease_secrets::{SecretStore, SecretString};
use serde_json::{Value, json};

struct Echo;

#[async_trait]
impl Capability for Echo {
    fn name(&self) -> &str {
        "echo"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        Ok(input)
    }
}

struct Echo2;

#[async_trait]
impl Capability for Echo2 {
    fn name(&self) -> &str {
        "echo2"
    }

    fn schema(&self) -> CapabilitySchema {
        CapabilitySchema {
            input: json!({"type": "object"}),
            output: json!(true),
        }
    }

    fn flags(&self) -> CapabilityFlags {
        CapabilityFlags::default()
    }

    async fn call(&self, _ctx: &CallCtx, input: Value) -> Result<Value, CapabilityError> {
        Ok(input)
    }
}

async fn services(dir: &Path) -> Registry {
    let inventory = Inventory::open(&dir.join("inventory.db")).await.unwrap();
    let dir = dir.to_path_buf();
    let secrets = tokio::task::spawn_blocking(move || {
        SecretStore::open(&dir, &SecretString::from("pw".to_owned()))
    })
    .await
    .unwrap()
    .unwrap();
    Registry::new(inventory, Arc::new(secrets), Arc::new(NoopJobs))
}

/// A `Instant` source a test advances by hand — virtual time, no sleeping.
struct ManualClock {
    now: Mutex<Instant>,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(Instant::now()),
        })
    }

    fn advance(&self, by: Duration) {
        let mut now = self.now.lock().unwrap();
        *now += by;
    }

    fn clock(self: &Arc<Self>) -> Box<dyn Fn() -> Instant + Send + Sync> {
        let this = Arc::clone(self);
        Box::new(move || *this.now.lock().unwrap())
    }
}

#[tokio::test]
async fn over_limit_calls_are_rate_limited_with_retry_after() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::new();
    let reg = services(dir.path())
        .await
        .with_rate_limit(Some(RateLimiter::with_clock(2.0, 3, clock.clock())));
    reg.register(Arc::new(Echo));

    // Frozen clock: the 3-token burst drains, then the next call is refused.
    for _ in 0..3 {
        reg.invoke(Actor::Human, "echo", json!({})).await.unwrap();
    }
    let err = reg
        .invoke(Actor::Human, "echo", json!({}))
        .await
        .unwrap_err();
    match err {
        CapabilityError::RateLimited { retry_after_ms } => {
            assert!(retry_after_ms > 0, "retry hint should be positive");
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(
        CapabilityError::RateLimited { retry_after_ms: 1 }.code(),
        "rate_limited"
    );

    // Refill: +1s at 2rps restores the budget.
    clock.advance(Duration::from_secs(1));
    reg.invoke(Actor::Human, "echo", json!({})).await.unwrap();
}

#[tokio::test]
async fn burst_up_to_the_limit_passes() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::new();
    let reg = services(dir.path())
        .await
        .with_rate_limit(Some(RateLimiter::with_clock(30.0, 60, clock.clock())));
    reg.register(Arc::new(Echo));

    // A page-load burst at the full burst size still fits; one more trips.
    for _ in 0..60 {
        reg.invoke(Actor::Human, "echo", json!({})).await.unwrap();
    }
    assert!(matches!(
        reg.invoke(Actor::Human, "echo", json!({})).await,
        Err(CapabilityError::RateLimited { .. })
    ));
}

#[tokio::test]
async fn ui_poll_cadence_never_trips_at_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::new();
    let reg = services(dir.path())
        .await
        .with_rate_limit(Some(RateLimiter::with_clock(30.0, 60, clock.clock())));
    reg.register(Arc::new(Echo));

    // The Terminal's job poll runs every 500ms: 120 polls == 60s of
    // virtual time, one token each — always under the 30rps refill.
    for _ in 0..120 {
        reg.invoke(Actor::Human, "echo", json!({})).await.unwrap();
        clock.advance(Duration::from_millis(500));
    }
}

#[tokio::test]
async fn buckets_are_independent_per_actor_and_capability() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::new();
    let reg = services(dir.path())
        .await
        .with_rate_limit(Some(RateLimiter::with_clock(1.0, 2, clock.clock())));
    reg.register(Arc::new(Echo));
    reg.register(Arc::new(Echo2));

    for _ in 0..2 {
        reg.invoke(Actor::Human, "echo", json!({})).await.unwrap();
    }
    // "echo" for this actor is spent...
    assert!(matches!(
        reg.invoke(Actor::Human, "echo", json!({})).await,
        Err(CapabilityError::RateLimited { .. })
    ));
    // ...but a different capability and a different actor each have
    // their own bucket.
    reg.invoke(Actor::Human, "echo2", json!({})).await.unwrap();
    reg.invoke(Actor::Agent("s1".to_string()), "echo", json!({}))
        .await
        .unwrap();
}

/// Buckets currently live forever once created — a limiter that runs for
/// the life of a long server and sees many distinct actors/capabilities
/// (e.g. one agent session id per bucket key) grows its map without
/// bound. An idle bucket (no call for an hour) should be reclaimed.
#[test]
fn idle_buckets_are_reclaimed() {
    let clock = ManualClock::new();
    let limiter = RateLimiter::with_clock(1.0, 2, clock.clock());
    limiter.check("actor-1", "echo").unwrap();
    assert_eq!(limiter.bucket_count(), 1);

    clock.advance(Duration::from_secs(3601));
    limiter.sweep();
    assert_eq!(
        limiter.bucket_count(),
        0,
        "a bucket idle for over an hour should be reclaimed"
    );
}

#[tokio::test]
async fn registry_without_a_limiter_is_unbounded() {
    let dir = tempfile::tempdir().unwrap();
    let reg = services(dir.path()).await;
    reg.register(Arc::new(Echo));

    for _ in 0..100 {
        reg.invoke(Actor::Human, "echo", json!({})).await.unwrap();
    }
}

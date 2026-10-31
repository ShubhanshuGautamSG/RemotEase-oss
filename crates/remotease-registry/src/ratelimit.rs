//! Per-(actor, capability) token-bucket rate limiting, enforced inside
//! the registry's dispatch so every caller — UI, MCP agent, or Wasm
//! host function — shares the same bound. The limiter protects the
//! expensive half of a call (schema compilation, capability work); it
//! runs only after capability lookup, so bucket keys can only ever be
//! real capability names and 404s stay cheap.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Default sustained rate per (actor, capability) bucket.
pub const DEFAULT_RATE_PER_SEC: f64 = 30.0;
/// Default burst capacity per (actor, capability) bucket — sized so a
/// page load's parallel capability calls fit comfortably.
pub const DEFAULT_BURST: u32 = 60;
/// A bucket untouched for this long is idle and reclaimable.
const IDLE_EVICTION: Duration = Duration::from_secs(60 * 60);
/// Hard cap on distinct `(actor, capability)` buckets — bounds memory
/// even if idle eviction alone can't keep up with distinct-key churn.
const MAX_BUCKETS: usize = 16_384;

/// A token bucket per `(actor, capability)` pair. Tokens refill at
/// `rate_per_sec` up to `burst`; each admitted call consumes one.
///
/// `check` takes the actor and capability as borrowed strings and
/// returns `Err(retry_after_ms)` when the bucket is empty. The clock is
/// injectable so tests run on virtual time — production code uses
/// [`RateLimiter::new`].
pub struct RateLimiter {
    rate_per_sec: f64,
    burst: f64,
    buckets: Mutex<HashMap<(String, String), Bucket>>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

impl RateLimiter {
    /// A limiter with the platform defaults (30 rps, burst 60).
    pub fn platform_default() -> Self {
        Self::new(DEFAULT_RATE_PER_SEC, DEFAULT_BURST)
    }

    /// A limiter refilling at `rate_per_sec` tokens/second, capped at
    /// `burst` tokens, on the wall clock.
    pub fn new(rate_per_sec: f64, burst: u32) -> Self {
        Self::with_clock(rate_per_sec, burst, Box::new(Instant::now))
    }

    /// Same, on a caller-supplied clock — tests advance time by hand.
    pub fn with_clock(
        rate_per_sec: f64,
        burst: u32,
        clock: Box<dyn Fn() -> Instant + Send + Sync>,
    ) -> Self {
        Self {
            rate_per_sec,
            burst: burst as f64,
            buckets: Mutex::new(HashMap::new()),
            clock,
        }
    }

    /// Consume one token for `(actor, capability)`. Returns
    /// `Err(retry_after_ms)` — how long until the next token exists —
    /// when the bucket is empty.
    pub fn check(&self, actor: &str, capability: &str) -> Result<(), u64> {
        let now = (self.clock)();
        let key = (actor.to_string(), capability.to_string());
        let mut buckets = self.buckets.lock().expect("ratelimit lock poisoned");
        if !buckets.contains_key(&key) && buckets.len() >= MAX_BUCKETS {
            // A brand-new key would push past the cap: try reclaiming idle
            // buckets first; if that doesn't free room (every bucket is
            // still active), evict whichever bucket was least recently
            // touched rather than let the map grow unbounded.
            Self::evict_idle(&mut buckets, now);
            if buckets.len() >= MAX_BUCKETS
                && let Some(oldest) = buckets
                    .iter()
                    .min_by_key(|(_, b)| b.at)
                    .map(|(k, _)| k.clone())
            {
                buckets.remove(&oldest);
            }
        }
        let bucket = buckets.entry(key).or_insert(Bucket {
            tokens: self.burst,
            at: now,
        });
        let elapsed = now.duration_since(bucket.at).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.rate_per_sec).min(self.burst);
        bucket.at = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let wait_secs = (1.0 - bucket.tokens) / self.rate_per_sec;
            Err((wait_secs * 1000.0).ceil().max(1.0) as u64)
        }
    }

    /// Reclaim buckets untouched for over [`IDLE_EVICTION`]. Safe to call
    /// at any time — a reclaimed bucket is indistinguishable from one that
    /// was never created, since `check` recreates it (full burst) on the
    /// next call.
    pub fn sweep(&self) {
        let now = (self.clock)();
        let mut buckets = self.buckets.lock().expect("ratelimit lock poisoned");
        Self::evict_idle(&mut buckets, now);
    }

    fn evict_idle(buckets: &mut HashMap<(String, String), Bucket>, now: Instant) {
        buckets.retain(|_, b| now.duration_since(b.at) < IDLE_EVICTION);
    }

    /// Live bucket count — for tests and metrics.
    pub fn bucket_count(&self) -> usize {
        self.buckets.lock().expect("ratelimit lock poisoned").len()
    }
}

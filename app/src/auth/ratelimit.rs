// app/src/auth/ratelimit.rs
//
// Small in-memory sliding-window rate limiter for the browser-facing auth
// endpoints (login start, reauth start, OIDC callback). std-only: keyed
// buckets of attempt timestamps, bounded in size and pruned
// periodically. State is per-process and best-effort.
//
// There is no username input anymore (OIDC sign-in), so the only key is
// the client IP. Handlers skip rate limiting when no client address is
// available (unit tests and non-TCP embeddings), see `ClientAddr`.
// Every start attempt is counted before any provider call; the callback
// counts every hit before touching the pending-login store.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::connect_info::MockConnectInfo;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;

/// Hard cap on distinct buckets held in memory. When inserting a new
/// bucket at the cap, expired buckets are pruned; if the map is still
/// full it is cleared (bounded memory, at the cost of resetting counters
/// when an attacker floods distinct keys).
pub const MAX_BUCKETS: usize = 10_000;

/// Login start: at most 30 attempts per client IP per 60 s window.
pub const LOGIN_PER_IP_LIMIT: usize = 30;
pub const LOGIN_PER_IP_WINDOW: Duration = Duration::from_secs(60);

/// Reauth (step-up) start: at most 30 attempts per client IP per 60 s.
pub const REAUTH_PER_IP_LIMIT: usize = 30;
pub const REAUTH_PER_IP_WINDOW: Duration = Duration::from_secs(60);

/// OIDC callback: at most 60 hits per client IP per 60 s window.
pub const CALLBACK_PER_IP_LIMIT: usize = 60;
pub const CALLBACK_PER_IP_WINDOW: Duration = Duration::from_secs(60);

/// Number of checks between full sweeps of expired buckets.
const CLEANUP_INTERVAL: usize = 1024;

struct Bucket {
    /// Attempt timestamps inside the trailing window, oldest first.
    hits: VecDeque<Instant>,
    window: Duration,
}

impl Bucket {
    fn prune(&mut self, now: Instant) {
        while let Some(oldest) = self.hits.front() {
            if now.saturating_duration_since(*oldest) >= self.window {
                self.hits.pop_front();
            } else {
                break;
            }
        }
    }
}

struct Inner {
    buckets: HashMap<String, Bucket>,
    ops_since_cleanup: usize,
    max_buckets: usize,
}

impl Inner {
    fn prune_expired(&mut self, now: Instant) {
        self.buckets.retain(|_, bucket| {
            bucket.prune(now);
            !bucket.hits.is_empty()
        });
    }
}

/// Keyed sliding-window rate limiter.
pub struct RateLimiter {
    inner: Mutex<Inner>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::with_max_buckets(MAX_BUCKETS)
    }

    /// Limiter with an explicit bucket cap (tests use small caps).
    pub fn with_max_buckets(max_buckets: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                buckets: HashMap::new(),
                ops_since_cleanup: 0,
                max_buckets: max_buckets.max(1),
            }),
        }
    }

    /// Record one attempt for `key`, allowing it while fewer than `limit`
    /// attempts occurred within the trailing `window`.
    ///
    /// `Ok(())`: attempt allowed and counted.
    /// `Err(retry_after_secs)`: attempt rejected; seconds until the oldest
    /// hit leaves the window (at least 1). A rejected attempt is not
    /// counted.
    pub fn check(&self, key: &str, limit: usize, window: Duration) -> Result<(), u64> {
        self.check_at(key, limit, window, Instant::now())
    }

    /// Clock-injected core, used directly by the expiry tests.
    fn check_at(&self, key: &str, limit: usize, window: Duration, now: Instant) -> Result<(), u64> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        inner.ops_since_cleanup = inner.ops_since_cleanup.wrapping_add(1);
        if inner.ops_since_cleanup >= CLEANUP_INTERVAL {
            inner.ops_since_cleanup = 0;
            inner.prune_expired(now);
        }

        // Bound the map: prune expired buckets first, then clear if an
        // attacker keeps minting fresh keys.
        if !inner.buckets.contains_key(key) && inner.buckets.len() >= inner.max_buckets {
            inner.prune_expired(now);
            if inner.buckets.len() >= inner.max_buckets {
                inner.buckets.clear();
            }
        }

        let bucket = inner
            .buckets
            .entry(key.to_string())
            .or_insert_with(|| Bucket {
                hits: VecDeque::new(),
                window,
            });
        bucket.window = window;
        bucket.prune(now);

        if limit == 0 || bucket.hits.len() >= limit {
            let retry_after = bucket
                .hits
                .front()
                .map(|oldest| {
                    let remaining = window.saturating_sub(now.saturating_duration_since(*oldest));
                    retry_after_secs(remaining)
                })
                .unwrap_or(1);
            return Err(retry_after);
        }

        bucket.hits.push_back(now);
        Ok(())
    }
}

/// Ceiling of `remaining` in whole seconds, at least 1.
fn retry_after_secs(remaining: Duration) -> u64 {
    let millis = remaining.as_millis();
    millis.div_ceil(1000).max(1) as u64
}

/// Per-IP auth endpoint limiter with the concrete policy applied.
pub struct AuthRateLimiter {
    limiter: RateLimiter,
}

impl Default for AuthRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthRateLimiter {
    pub fn new() -> Self {
        Self {
            limiter: RateLimiter::new(),
        }
    }

    /// Count one login-start attempt against the client IP.
    pub fn check_login(&self, client_ip: IpAddr) -> Result<(), u64> {
        let key = format!("login:ip:{client_ip}");
        self.limiter
            .check(&key, LOGIN_PER_IP_LIMIT, LOGIN_PER_IP_WINDOW)
    }

    /// Count one reauth-start attempt against the client IP.
    pub fn check_reauth(&self, client_ip: IpAddr) -> Result<(), u64> {
        let key = format!("reauth:ip:{client_ip}");
        self.limiter
            .check(&key, REAUTH_PER_IP_LIMIT, REAUTH_PER_IP_WINDOW)
    }

    /// Count one OIDC callback hit against the client IP.
    pub fn check_callback(&self, client_ip: IpAddr) -> Result<(), u64> {
        let key = format!("callback:ip:{client_ip}");
        self.limiter
            .check(&key, CALLBACK_PER_IP_LIMIT, CALLBACK_PER_IP_WINDOW)
    }
}

/// Optional client socket address for rate-limit keying.
///
/// axum 0.8's [`ConnectInfo`] implements `FromRequestParts` but not
/// `OptionalFromRequestParts`, so `Option<ConnectInfo<SocketAddr>>` is not
/// a valid handler argument. This extractor performs the optional lookup
/// itself: `Some` when the router is served with
/// `into_make_service_with_connect_info::<SocketAddr>()` (or a test inserts
/// `ConnectInfo` / `MockConnectInfo` into the request extensions), `None`
/// otherwise. Handlers skip rate limiting when it is `None` (unit tests and
/// non-TCP embeddings).
pub struct ClientAddr(pub Option<SocketAddr>);

impl<S> FromRequestParts<S> for ClientAddr
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0)
            .or_else(|| {
                parts
                    .extensions
                    .get::<MockConnectInfo<SocketAddr>>()
                    .map(|mock| mock.0)
            });
        Ok(Self(addr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_up_to_limit_then_rejects_with_retry_after() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        let window = Duration::from_secs(60);

        for i in 0..3 {
            assert_eq!(
                limiter.check_at("k", 3, window, now),
                Ok(()),
                "attempt {i} should pass"
            );
        }
        let retry = limiter
            .check_at("k", 3, window, now)
            .expect_err("4th attempt rejected");
        assert_eq!(retry, 60, "fresh window retry-after is the full window");
    }

    #[test]
    fn window_expiry_frees_old_attempts() {
        let limiter = RateLimiter::new();
        let start = Instant::now();
        let window = Duration::from_secs(60);

        assert_eq!(limiter.check_at("k", 2, window, start), Ok(()));
        assert_eq!(limiter.check_at("k", 2, window, start), Ok(()));
        assert!(limiter.check_at("k", 2, window, start).is_err());

        // 30 s later: still both hits inside the window.
        let mid = start + Duration::from_secs(30);
        let retry = limiter
            .check_at("k", 2, window, mid)
            .expect_err("still limited");
        assert_eq!(retry, 30);

        // Exactly at the window edge the first hit expires.
        let edge = start + Duration::from_secs(60);
        assert_eq!(limiter.check_at("k", 2, window, edge), Ok(()));
        // One slot left (second original hit at start is also expired at
        // edge, plus the new one -> len 1, so one more passes).
        assert_eq!(limiter.check_at("k", 2, window, edge), Ok(()));
        assert!(limiter.check_at("k", 2, window, edge).is_err());

        // Well past the window everything is free again.
        let later = edge + Duration::from_secs(120);
        assert_eq!(limiter.check_at("k", 2, window, later), Ok(()));
        assert_eq!(limiter.check_at("k", 2, window, later), Ok(()));
    }

    #[test]
    fn keys_are_isolated() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        let window = Duration::from_secs(60);

        assert_eq!(limiter.check_at("a", 1, window, now), Ok(()));
        assert!(limiter.check_at("a", 1, window, now).is_err());
        // Another key is unaffected by "a" being exhausted.
        assert_eq!(limiter.check_at("b", 1, window, now), Ok(()));
        assert!(limiter.check_at("b", 1, window, now).is_err());
    }

    #[test]
    fn rejected_attempts_are_not_counted() {
        let limiter = RateLimiter::new();
        let now = Instant::now();
        let window = Duration::from_secs(60);

        assert_eq!(limiter.check_at("k", 1, window, now), Ok(()));
        for _ in 0..5 {
            assert!(limiter.check_at("k", 1, window, now).is_err());
        }
        // Only the single allowed hit occupies the window.
        let after = now + Duration::from_secs(60);
        assert_eq!(limiter.check_at("k", 1, window, after), Ok(()));
        assert!(limiter.check_at("k", 1, window, after).is_err());
    }

    #[test]
    fn cap_bounds_bucket_count() {
        let limiter = RateLimiter::with_max_buckets(3);
        let now = Instant::now();
        let window = Duration::from_secs(60);

        for i in 0..3 {
            assert_eq!(limiter.check_at(&format!("k{i}"), 1, window, now), Ok(()));
        }
        {
            let inner = limiter.inner.lock().expect("lock");
            assert_eq!(inner.buckets.len(), 3);
        }

        // Inserting a 4th fresh key at the cap prunes nothing (all fresh)
        // and clears the map instead of growing past the cap.
        assert_eq!(limiter.check_at("k3", 1, window, now), Ok(()));
        {
            let inner = limiter.inner.lock().expect("lock");
            assert_eq!(inner.buckets.len(), 1, "map cleared at cap");
        }
    }

    #[test]
    fn cap_prunes_expired_before_clearing() {
        let limiter = RateLimiter::with_max_buckets(2);
        let start = Instant::now();
        let window = Duration::from_secs(10);

        assert_eq!(limiter.check_at("old1", 1, window, start), Ok(()));
        assert_eq!(limiter.check_at("old2", 1, window, start), Ok(()));

        // Both old buckets are expired; inserting a new key prunes them
        // instead of clearing live state.
        let later = start + Duration::from_secs(11);
        assert_eq!(limiter.check_at("new", 1, window, later), Ok(()));
        assert_eq!(limiter.check_at("old1", 1, window, later), Ok(()));
        let inner = limiter.inner.lock().expect("lock");
        assert!(inner.buckets.contains_key("new"));
        assert!(inner.buckets.contains_key("old1"));
    }

    #[test]
    fn periodic_cleanup_drops_expired_buckets() {
        let limiter = RateLimiter::with_max_buckets(100);
        let start = Instant::now();
        let window = Duration::from_secs(5);

        assert_eq!(limiter.check_at("stale", 1, window, start), Ok(()));
        let later = start + Duration::from_secs(10);
        // Drive the op counter to the cleanup interval (limit high enough
        // that every one of these checks is allowed).
        for _ in 0..CLEANUP_INTERVAL {
            assert_eq!(
                limiter.check_at("live", CLEANUP_INTERVAL + 1, window, later),
                Ok(())
            );
        }
        let inner = limiter.inner.lock().expect("lock");
        assert!(!inner.buckets.contains_key("stale"), "expired bucket swept");
    }

    #[test]
    fn login_policy_limits_per_ip() {
        let limiter = AuthRateLimiter::new();
        let ip: IpAddr = "203.0.113.9".parse().expect("ip");
        for i in 0..LOGIN_PER_IP_LIMIT {
            assert_eq!(
                limiter.check_login(ip),
                Ok(()),
                "attempt {i} under ip limit"
            );
        }
        let retry = limiter.check_login(ip).expect_err("ip bucket exhausted");
        assert!((1..=60).contains(&retry), "retry after: {retry}");
        // Another IP is unaffected.
        assert_eq!(
            limiter.check_login("203.0.113.10".parse().expect("ip")),
            Ok(())
        );
    }

    #[test]
    fn reauth_policy_limits_per_ip() {
        let limiter = AuthRateLimiter::new();
        let ip: IpAddr = "203.0.113.20".parse().expect("ip");
        for i in 0..REAUTH_PER_IP_LIMIT {
            assert_eq!(limiter.check_reauth(ip), Ok(()), "attempt {i}");
        }
        let retry = limiter.check_reauth(ip).expect_err("reauth ip bucket");
        assert!((1..=60).contains(&retry), "retry after: {retry}");
        assert_eq!(
            limiter.check_reauth("203.0.113.21".parse().expect("ip")),
            Ok(())
        );
    }

    #[test]
    fn callback_policy_limits_per_ip() {
        let limiter = AuthRateLimiter::new();
        let ip: IpAddr = "203.0.113.30".parse().expect("ip");
        for i in 0..CALLBACK_PER_IP_LIMIT {
            assert_eq!(limiter.check_callback(ip), Ok(()), "attempt {i}");
        }
        let retry = limiter.check_callback(ip).expect_err("callback ip bucket");
        assert!((1..=60).contains(&retry), "retry after: {retry}");
        assert_eq!(
            limiter.check_callback("203.0.113.31".parse().expect("ip")),
            Ok(())
        );
    }

    #[test]
    fn endpoint_buckets_are_independent_for_same_ip() {
        let limiter = AuthRateLimiter::new();
        let ip: IpAddr = "203.0.113.40".parse().expect("ip");
        // Exhaust only the login bucket.
        for _ in 0..LOGIN_PER_IP_LIMIT {
            assert!(limiter.check_login(ip).is_ok());
        }
        assert!(limiter.check_login(ip).is_err());
        // Callback and reauth buckets for the same IP are untouched.
        assert!(limiter.check_callback(ip).is_ok());
        assert!(limiter.check_reauth(ip).is_ok());
    }

    #[test]
    fn retry_after_rounds_up_and_never_zero() {
        assert_eq!(retry_after_secs(Duration::from_millis(1)), 1);
        assert_eq!(retry_after_secs(Duration::from_millis(1000)), 1);
        assert_eq!(retry_after_secs(Duration::from_millis(1001)), 2);
        assert_eq!(retry_after_secs(Duration::from_secs(0)), 1);
    }
}

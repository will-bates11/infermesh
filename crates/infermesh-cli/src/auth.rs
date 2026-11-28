//! HTTP API authentication state.
//!
//! Supports multiple named API keys so a single node can be shared by several
//! callers: each key identifies a distinct caller for usage attribution and
//! carries an optional per-minute request quota. The original single
//! `[auth] api_key` form is still accepted and is treated as a key named
//! `"default"`.
//!
//! Every key has a scope. A named key is limited to inference unless its
//! config entry says `scope = "admin"`; the legacy `api_key` is always admin,
//! so a node with one key behaves as it always has. The scope decides whether
//! the key may use the management routes, see [`AuthState::is_admin`].
//!
//! The token comparison is constant-time per key (via `subtle`). All
//! configured keys are compared on every request so total comparison time does
//! not depend on which key (if any) matched.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use infermesh_core::config::{AuthConfig, KeyScope};
use subtle::ConstantTimeEq;

use crate::prom_metrics;

/// Extract the token from an `Authorization` header value.
///
/// The scheme is matched case-insensitively, as RFC 9110 section 11.1
/// requires. It was compared as the literal `Bearer `, so a client that sent
/// `bearer` was told its key was invalid when it was not.
pub fn bearer_token(header: &str) -> Option<&str> {
    let (scheme, rest) = header.trim().split_once(' ')?;
    let token = rest.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// One resolved API key: the secret plus its attribution name and optional
/// quota. `requests` counts admitted requests for this key; `prompt_tokens` /
/// `completion_tokens` accumulate this caller's token usage.
struct ApiKey {
    name: String,
    secret: String,
    rate_per_minute: Option<u32>,
    scope: KeyScope,
    requests: AtomicU64,
    prompt_tokens: AtomicU64,
    completion_tokens: AtomicU64,
}

/// Result of authenticating a request's Bearer token.
pub enum AuthOutcome {
    /// Auth is not configured; the request passes through unauthenticated.
    Disabled,
    /// Token matched key at this index and passed its rate limit.
    Authorized(usize),
    /// Token matched a key but that key is over its per-minute quota. The
    /// second value is how many whole seconds until the bucket next holds a
    /// token, for the `Retry-After` header.
    RateLimited(usize, u64),
    /// No configured key matched (or no token was supplied).
    Unauthenticated,
}

/// Per-key usage snapshot surfaced on `/v1/status`.
#[derive(serde::Serialize)]
pub struct KeyUsage {
    pub name: String,
    pub scope: &'static str,
    pub rate_per_minute: Option<u32>,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// The API key a request authenticated as, carried in request extensions from
/// the auth middleware to the handlers so token usage can be attributed.
/// `None` means the request was unauthenticated (auth disabled).
#[derive(Clone, Copy, Default)]
pub struct CallerId(pub Option<usize>);

/// Handle a request handler uses to attribute token usage to its caller.
/// Cheap to clone (holds an `Arc`); recording is a no-op for unauthenticated
/// requests.
#[derive(Clone)]
pub struct Caller {
    auth: Arc<AuthState>,
    idx: Option<usize>,
}

impl Caller {
    pub fn new(auth: Arc<AuthState>, id: CallerId) -> Self {
        Self { auth, idx: id.0 }
    }

    /// Attribute `prompt_tokens` / `completion_tokens` to this caller's key.
    /// No-op when the request was unauthenticated.
    pub fn record(&self, prompt_tokens: u32, completion_tokens: u32) {
        if let Some(idx) = self.idx {
            self.auth
                .record_tokens(idx, prompt_tokens, completion_tokens);
        }
    }
}

/// Runtime authentication state for the HTTP proxy. Cheap to clone via `Arc`
/// in `AppState`.
pub struct AuthState {
    keys: Vec<ApiKey>,
    limiter: KeyRateLimiter,
}

impl AuthState {
    /// Build auth state from config. Merges the legacy single `api_key` (as a
    /// key named `"default"`) with any named `keys`. Entries with an empty
    /// secret are skipped. When no usable key results, auth is disabled.
    pub fn from_config(cfg: &AuthConfig) -> Self {
        let mut keys: Vec<ApiKey> = Vec::new();

        if let Some(secret) = cfg.api_key.as_ref().filter(|s| !s.is_empty()) {
            keys.push(ApiKey {
                name: "default".to_string(),
                secret: secret.clone(),
                rate_per_minute: None,
                // The single-key form predates scopes and is how a one-person
                // node is administered, so it keeps full access.
                scope: KeyScope::Admin,
                requests: AtomicU64::new(0),
                prompt_tokens: AtomicU64::new(0),
                completion_tokens: AtomicU64::new(0),
            });
        }

        for k in &cfg.keys {
            if k.key.is_empty() {
                tracing::warn!(name = %k.name, "skipping API key with empty secret");
                continue;
            }
            // `Config::load` refuses an unrecognized scope before the daemon
            // gets here. A config built some other way falls to the lesser
            // privilege rather than the greater one.
            let scope = k.resolved_scope().unwrap_or_else(|raw| {
                tracing::warn!(
                    name = %k.name,
                    scope = %raw,
                    "unrecognized API key scope; treating the key as inference-only"
                );
                KeyScope::Inference
            });
            keys.push(ApiKey {
                name: k.name.clone(),
                secret: k.key.clone(),
                rate_per_minute: k.rate_per_minute,
                scope,
                requests: AtomicU64::new(0),
                prompt_tokens: AtomicU64::new(0),
                completion_tokens: AtomicU64::new(0),
            });
        }

        let limiter = KeyRateLimiter::new(keys.len());
        Self { keys, limiter }
    }

    /// True when at least one key is configured (auth is enforced).
    pub fn is_enabled(&self) -> bool {
        !self.keys.is_empty()
    }

    /// Authenticate a Bearer token (already stripped of the `Bearer ` prefix).
    /// `None` means no usable token was supplied.
    pub fn authenticate(&self, token: Option<&str>) -> AuthOutcome {
        if self.keys.is_empty() {
            return AuthOutcome::Disabled;
        }
        let Some(token) = token else {
            return AuthOutcome::Unauthenticated;
        };

        // Compare against every key (no early exit) so timing does not reveal
        // which key matched.
        let mut matched: Option<usize> = None;
        for (i, key) in self.keys.iter().enumerate() {
            if key.secret.as_bytes().ct_eq(token.as_bytes()).into() {
                matched = Some(i);
            }
        }

        let Some(idx) = matched else {
            return AuthOutcome::Unauthenticated;
        };

        if let Some(cap) = self.keys[idx].rate_per_minute
            && let Err(retry_after_secs) = self.limiter.try_acquire(idx, cap)
        {
            return AuthOutcome::RateLimited(idx, retry_after_secs);
        }
        AuthOutcome::Authorized(idx)
    }

    /// Record that a request for key `idx` completed with `status`. Bumps the
    /// per-key request count and the Prometheus per-key counter.
    pub fn record_request(&self, idx: usize, status: &str) {
        let Some(key) = self.keys.get(idx) else {
            return;
        };
        key.requests.fetch_add(1, Ordering::Relaxed);
        prom_metrics::REQUESTS_BY_KEY
            .with_label_values(&[key.name.as_str(), status])
            .inc();
    }

    /// Attribute token usage to key `idx`. Bumps the per-key prompt/completion
    /// counters and the Prometheus per-key token counter.
    pub fn record_tokens(&self, idx: usize, prompt_tokens: u32, completion_tokens: u32) {
        let Some(key) = self.keys.get(idx) else {
            return;
        };
        if prompt_tokens > 0 {
            key.prompt_tokens
                .fetch_add(prompt_tokens as u64, Ordering::Relaxed);
            prom_metrics::TOKENS_BY_KEY
                .with_label_values(&[key.name.as_str(), "prompt"])
                .inc_by(prompt_tokens as u64);
        }
        if completion_tokens > 0 {
            key.completion_tokens
                .fetch_add(completion_tokens as u64, Ordering::Relaxed);
            prom_metrics::TOKENS_BY_KEY
                .with_label_values(&[key.name.as_str(), "completion"])
                .inc_by(completion_tokens as u64);
        }
    }

    /// Whether a caller may use the management routes.
    ///
    /// `CallerId(None)` only ever comes from a node with no keys configured,
    /// where every caller already has the whole API, so it counts as admin.
    /// An index that matches no key is refused: it cannot be produced by the
    /// auth middleware, and "unknown caller" must never resolve to the higher
    /// privilege.
    pub fn is_admin(&self, caller: CallerId) -> bool {
        match caller.0 {
            None => true,
            Some(idx) => self
                .keys
                .get(idx)
                .is_some_and(|k| k.scope == KeyScope::Admin),
        }
    }

    /// Name and scope of every configured key, for the startup log. Never
    /// includes a secret.
    pub fn key_scopes(&self) -> Vec<(&str, KeyScope)> {
        self.keys
            .iter()
            .map(|k| (k.name.as_str(), k.scope))
            .collect()
    }

    /// The name of the key at `idx`, for logging/errors.
    pub fn key_name(&self, idx: usize) -> &str {
        self.keys.get(idx).map(|k| k.name.as_str()).unwrap_or("")
    }

    /// Per-key usage snapshot for `/v1/status`. Empty when auth is disabled.
    pub fn key_usage(&self) -> Vec<KeyUsage> {
        self.keys
            .iter()
            .map(|k| KeyUsage {
                name: k.name.clone(),
                scope: k.scope.as_str(),
                rate_per_minute: k.rate_per_minute,
                requests: k.requests.load(Ordering::Relaxed),
                prompt_tokens: k.prompt_tokens.load(Ordering::Relaxed),
                completion_tokens: k.completion_tokens.load(Ordering::Relaxed),
            })
            .collect()
    }
}

/// In-memory per-key token-bucket limiter, one bucket per key index. Mirrors
/// the peer rate limiter in `infermesh_core::trust`: a bucket refills at
/// `cap_per_minute / 60` tokens per second up to a cap of `cap_per_minute`.
/// Unlike the peer limiter it is not snapshotted to disk; API-key quotas are a
/// soft per-minute cap and a daemon restart resetting them is acceptable.
struct KeyRateLimiter {
    buckets: Mutex<Vec<Bucket>>,
}

struct Bucket {
    tokens: f64,
    last_refill: Instant,
    initialized: bool,
}

impl KeyRateLimiter {
    fn new(n: usize) -> Self {
        let mut buckets = Vec::with_capacity(n);
        for _ in 0..n {
            buckets.push(Bucket {
                tokens: 0.0,
                last_refill: Instant::now(),
                initialized: false,
            });
        }
        Self {
            buckets: Mutex::new(buckets),
        }
    }

    /// Try to consume one token for key `idx`. `Err` carries the whole
    /// seconds until a token will be available, rounded up and at least 1, so
    /// a caller that waits exactly that long is admitted.
    fn try_acquire(&self, idx: usize, cap_per_minute: u32) -> Result<(), u64> {
        // A quota of zero never refills. A minute is as good an answer as
        // any; the key is switched off until the config changes.
        if cap_per_minute == 0 {
            return Err(60);
        }
        let mut buckets = self.buckets.lock().unwrap();
        let Some(bucket) = buckets.get_mut(idx) else {
            return Err(60);
        };
        let now = Instant::now();
        let cap = cap_per_minute as f64;
        let refill_per_sec = cap / 60.0;

        // A fresh bucket starts full so an idle caller is not penalized.
        if !bucket.initialized {
            bucket.tokens = cap;
            bucket.last_refill = now;
            bucket.initialized = true;
        } else {
            let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
            bucket.tokens = (bucket.tokens + elapsed * refill_per_sec).min(cap);
            bucket.last_refill = now;
        }

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let wait = (1.0 - bucket.tokens) / refill_per_sec;
            Err((wait.ceil() as u64).max(1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infermesh_core::config::ApiKeyConfig;

    fn cfg(api_key: Option<&str>, keys: Vec<ApiKeyConfig>) -> AuthConfig {
        AuthConfig {
            api_key: api_key.map(|s| s.to_string()),
            keys,
        }
    }

    fn key(name: &str, secret: &str, rate: Option<u32>) -> ApiKeyConfig {
        ApiKeyConfig {
            name: name.to_string(),
            key: secret.to_string(),
            rate_per_minute: rate,
            scope: None,
        }
    }

    fn scoped(name: &str, secret: &str, scope: &str) -> ApiKeyConfig {
        ApiKeyConfig {
            scope: Some(scope.to_string()),
            ..key(name, secret, None)
        }
    }

    fn caller(auth: &AuthState, token: &str) -> CallerId {
        match auth.authenticate(Some(token)) {
            AuthOutcome::Authorized(idx) => CallerId(Some(idx)),
            _ => panic!("{token} did not authenticate"),
        }
    }

    #[test]
    fn named_key_defaults_to_inference_scope() {
        let auth = AuthState::from_config(&cfg(None, vec![key("alice", "sk-alice", None)]));
        let alice = caller(&auth, "sk-alice");
        assert!(!auth.is_admin(alice));
    }

    #[test]
    fn named_key_with_admin_scope_is_admin() {
        let auth = AuthState::from_config(&cfg(None, vec![scoped("ops", "sk-ops", "admin")]));
        assert!(auth.is_admin(caller(&auth, "sk-ops")));
    }

    #[test]
    fn legacy_api_key_is_admin_alongside_inference_keys() {
        let auth =
            AuthState::from_config(&cfg(Some("master"), vec![key("alice", "sk-alice", None)]));
        assert!(auth.is_admin(caller(&auth, "master")));
        assert!(!auth.is_admin(caller(&auth, "sk-alice")));
    }

    #[test]
    fn unauthenticated_node_treats_every_caller_as_admin() {
        let auth = AuthState::from_config(&cfg(None, vec![]));
        assert!(auth.is_admin(CallerId(None)));
    }

    #[test]
    fn unknown_caller_index_is_never_admin() {
        let auth = AuthState::from_config(&cfg(None, vec![scoped("ops", "sk-ops", "admin")]));
        assert!(!auth.is_admin(CallerId(Some(99))));
    }

    #[test]
    fn unrecognized_scope_degrades_to_inference_not_admin() {
        // Config::load rejects this; the fallback only matters for a config
        // assembled in code, and must still pick the lesser privilege.
        let auth = AuthState::from_config(&cfg(None, vec![scoped("ops", "sk-ops", "Admin")]));
        assert!(!auth.is_admin(caller(&auth, "sk-ops")));
    }

    #[test]
    fn key_usage_reports_each_scope() {
        let auth = AuthState::from_config(&cfg(
            Some("master"),
            vec![
                key("alice", "sk-alice", None),
                scoped("ops", "sk-ops", "admin"),
            ],
        ));
        let scopes: Vec<(String, &str)> = auth
            .key_usage()
            .into_iter()
            .map(|k| (k.name, k.scope))
            .collect();
        assert_eq!(
            scopes,
            vec![
                ("default".to_string(), "admin"),
                ("alice".to_string(), "inference"),
                ("ops".to_string(), "admin"),
            ]
        );
    }

    #[test]
    fn no_keys_means_disabled() {
        let auth = AuthState::from_config(&cfg(None, vec![]));
        assert!(!auth.is_enabled());
        assert!(matches!(auth.authenticate(None), AuthOutcome::Disabled));
    }

    #[test]
    fn legacy_api_key_authenticates_as_default() {
        let auth = AuthState::from_config(&cfg(Some("secret123"), vec![]));
        assert!(auth.is_enabled());
        assert!(matches!(
            auth.authenticate(Some("secret123")),
            AuthOutcome::Authorized(_)
        ));
        assert!(matches!(
            auth.authenticate(Some("wrong")),
            AuthOutcome::Unauthenticated
        ));
        assert!(matches!(
            auth.authenticate(None),
            AuthOutcome::Unauthenticated
        ));
    }

    #[test]
    fn multiple_named_keys_each_authenticate() {
        let auth = AuthState::from_config(&cfg(
            None,
            vec![key("alice", "sk-alice", None), key("bob", "sk-bob", None)],
        ));
        let a = auth.authenticate(Some("sk-alice"));
        let b = auth.authenticate(Some("sk-bob"));
        assert!(matches!(a, AuthOutcome::Authorized(_)));
        assert!(matches!(b, AuthOutcome::Authorized(_)));
        // The two keys resolve to different callers.
        if let (AuthOutcome::Authorized(ia), AuthOutcome::Authorized(ib)) = (a, b) {
            assert_ne!(ia, ib);
            assert_eq!(auth.key_name(ia), "alice");
            assert_eq!(auth.key_name(ib), "bob");
        }
        assert!(matches!(
            auth.authenticate(Some("sk-nobody")),
            AuthOutcome::Unauthenticated
        ));
    }

    #[test]
    fn empty_secret_is_skipped() {
        let auth = AuthState::from_config(&cfg(None, vec![key("blank", "", None)]));
        assert!(!auth.is_enabled());
    }

    #[test]
    fn per_key_rate_limit_trips_after_quota() {
        let auth = AuthState::from_config(&cfg(None, vec![key("capped", "sk-capped", Some(3))]));
        // First 3 admitted, 4th rejected (bucket started full at cap=3).
        for _ in 0..3 {
            assert!(matches!(
                auth.authenticate(Some("sk-capped")),
                AuthOutcome::Authorized(_)
            ));
        }
        assert!(matches!(
            auth.authenticate(Some("sk-capped")),
            AuthOutcome::RateLimited(_, _)
        ));
    }

    #[test]
    fn rate_limited_outcome_says_how_long_to_wait() {
        // 3 per minute refills one token every 20 seconds. Having just spent
        // the last one, the wait is a full interval, and never zero.
        let auth = AuthState::from_config(&cfg(None, vec![key("capped", "sk-capped", Some(3))]));
        for _ in 0..3 {
            auth.authenticate(Some("sk-capped"));
        }
        match auth.authenticate(Some("sk-capped")) {
            AuthOutcome::RateLimited(_, secs) => {
                assert!((1..=20).contains(&secs), "retry after {secs}s")
            }
            _ => panic!("the fourth request must be rate limited"),
        }
        // A quota of zero still answers with a usable value.
        let off = AuthState::from_config(&cfg(None, vec![key("off", "sk-off", Some(0))]));
        assert!(matches!(
            off.authenticate(Some("sk-off")),
            AuthOutcome::RateLimited(_, 60)
        ));
    }

    #[test]
    fn bearer_scheme_is_matched_without_regard_to_case() {
        for header in [
            "Bearer sk-1",
            "bearer sk-1",
            "BEARER sk-1",
            "Bearer   sk-1",
            "  Bearer sk-1  ",
        ] {
            assert_eq!(bearer_token(header), Some("sk-1"), "{header:?}");
        }
        for header in ["", "Bearer", "Bearer ", "Basic sk-1", "sk-1", "Bearersk-1"] {
            assert_eq!(bearer_token(header), None, "{header:?}");
        }
        // The token itself is not altered: keys are compared byte for byte.
        assert_eq!(bearer_token("bearer SK-Mixed"), Some("SK-Mixed"));
    }

    #[test]
    fn uncapped_key_is_never_rate_limited() {
        let auth = AuthState::from_config(&cfg(None, vec![key("free", "sk-free", None)]));
        for _ in 0..100 {
            assert!(matches!(
                auth.authenticate(Some("sk-free")),
                AuthOutcome::Authorized(_)
            ));
        }
    }

    #[test]
    fn usage_reflects_recorded_requests() {
        let auth = AuthState::from_config(&cfg(None, vec![key("alice", "sk-alice", Some(60))]));
        let AuthOutcome::Authorized(idx) = auth.authenticate(Some("sk-alice")) else {
            panic!("expected authorized");
        };
        auth.record_request(idx, "200");
        auth.record_request(idx, "200");
        let usage = auth.key_usage();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].name, "alice");
        assert_eq!(usage[0].rate_per_minute, Some(60));
        assert_eq!(usage[0].requests, 2);
    }

    #[test]
    fn usage_reflects_recorded_tokens() {
        let auth = AuthState::from_config(&cfg(None, vec![key("alice", "sk-alice", None)]));
        let AuthOutcome::Authorized(idx) = auth.authenticate(Some("sk-alice")) else {
            panic!("expected authorized");
        };
        auth.record_tokens(idx, 5, 3);
        auth.record_tokens(idx, 10, 7);
        let usage = auth.key_usage();
        assert_eq!(usage[0].prompt_tokens, 15);
        assert_eq!(usage[0].completion_tokens, 10);
    }
}

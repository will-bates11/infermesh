//! Per-peer authorization policy for relay requests.
//!
//! A `TrustPolicy` decides, for each (peer, model) pair, whether the
//! peer is allowed to issue a relay request through this node. It is
//! persisted as `trust.toml` alongside the daemon's data directory and
//! can be edited by hand or via the `meshgpu trust` subcommand.
//!
//! Defaults are open: a node with no `trust.toml` keeps the historical
//! "any connected peer can use any model" behavior so existing LAN
//! deployments do not silently lock out their own peers when they
//! upgrade. To harden, set `default_allow = false` and list explicit
//! grants.
//!
//! Rate limiting is per-peer, in-memory only (no persistence across
//! restarts). A peer's bucket refills at `rate_per_minute / 60` tokens
//! per second up to a cap of `rate_per_minute` tokens.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Top-level policy: a list of per-peer grants plus a default-allow
/// switch that controls what happens to peers without an explicit
/// entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustPolicy {
    /// When true (the default), peers not listed in `grants` are still
    /// allowed to issue relay requests. When false, only listed peers
    /// can; everything else is denied with "peer not in policy".
    #[serde(default = "default_true")]
    pub default_allow: bool,

    /// Per-peer grants. The first matching entry wins.
    #[serde(default)]
    pub grants: Vec<TrustGrant>,
}

fn default_true() -> bool {
    true
}

impl Default for TrustPolicy {
    fn default() -> Self {
        Self::allow_all()
    }
}

/// One row in the policy table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustGrant {
    /// Peer's Ed25519 public key as 64 lowercase hex chars (32 bytes).
    pub peer: String,

    /// Glob patterns matched against the requested model name. Supports
    /// "*" (any), "prefix*", "*suffix", and exact strings. An empty
    /// vec means "deny everything for this peer" and is the explicit
    /// shape produced by `meshgpu trust revoke`.
    #[serde(default)]
    pub models: Vec<String>,

    /// Maximum requests per minute. None = unlimited.
    #[serde(default)]
    pub rate_per_minute: Option<u32>,

    /// Unix seconds after which this grant is no longer valid.
    #[serde(default)]
    pub expires_at: Option<u64>,

    /// Free-form note for the operator ("Bob's laptop", "tier: paid").
    #[serde(default)]
    pub note: Option<String>,
}

/// Outcome of a policy check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustDecision {
    Allow,
    /// Caller should refuse the request. Carries a human-readable
    /// reason that ends up in the responder's logs.
    Deny(String),
}

impl TrustPolicy {
    /// Open policy: every peer, every model, no limits. The default
    /// when no `trust.toml` exists.
    pub fn allow_all() -> Self {
        Self {
            default_allow: true,
            grants: Vec::new(),
        }
    }

    /// Locked-down policy: nothing is allowed until grants are added.
    pub fn deny_all() -> Self {
        Self {
            default_allow: false,
            grants: Vec::new(),
        }
    }

    /// Standard on-disk filename inside the data directory.
    pub fn default_path(data_dir: &Path) -> std::path::PathBuf {
        data_dir.join("trust.toml")
    }

    pub fn load_or_default(data_dir: &Path) -> Self {
        let path = Self::default_path(data_dir);
        match std::fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).unwrap_or_else(|e| {
                eprintln!("warning: failed to parse {}: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let s = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(path, s)
    }

    /// Decide whether `peer` may invoke `model`. Pure function; the
    /// rate limiter is checked separately by the caller because it
    /// holds mutable state.
    pub fn evaluate(&self, peer: &[u8; 32], model: &str) -> TrustDecision {
        let peer_hex = hex_encode_32(peer);
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        for grant in &self.grants {
            if !grant.peer.eq_ignore_ascii_case(&peer_hex) {
                continue;
            }
            if let Some(exp) = grant.expires_at
                && exp <= now_secs
            {
                return TrustDecision::Deny("grant expired".into());
            }
            if grant.models.is_empty() {
                return TrustDecision::Deny("peer explicitly revoked".into());
            }
            for pat in &grant.models {
                if glob_match(pat, model) {
                    return TrustDecision::Allow;
                }
            }
            return TrustDecision::Deny(format!("model '{model}' not allowed for peer"));
        }

        if self.default_allow {
            TrustDecision::Allow
        } else {
            TrustDecision::Deny("peer not in trust policy".into())
        }
    }

    /// Look up the per-peer rate cap; returns None when the peer has
    /// no entry or no per-minute limit set.
    pub fn rate_limit_for(&self, peer: &[u8; 32]) -> Option<u32> {
        let peer_hex = hex_encode_32(peer);
        self.grants
            .iter()
            .find(|g| g.peer.eq_ignore_ascii_case(&peer_hex))
            .and_then(|g| g.rate_per_minute)
    }
}

/// Per-peer token-bucket rate limiter. Shared across all relay handlers
/// so concurrent requests from the same peer compete for the same
/// bucket. Held by the Mesh and looked up per request.
#[derive(Default)]
pub struct RateLimiter {
    state: Mutex<HashMap<[u8; 32], BucketState>>,
}

struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Try to consume one token for `peer`. Returns true if the request
    /// is admitted. The bucket size and refill rate are both
    /// `cap_per_minute`; a peer that goes idle accrues up to its full
    /// minute's worth of capacity, no more.
    pub fn try_acquire(&self, peer: &[u8; 32], cap_per_minute: u32) -> bool {
        if cap_per_minute == 0 {
            return false;
        }
        let mut state = self.state.lock();
        let now = Instant::now();
        let cap = cap_per_minute as f64;
        let refill_per_sec = cap / 60.0;

        let bucket = state.entry(*peer).or_insert(BucketState {
            tokens: cap,
            last_refill: now,
        });

        let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * refill_per_sec).min(cap);
        bucket.last_refill = now;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Encode a 32-byte key as 64 lowercase hex chars. Kept in this module
/// (instead of pulling in the `hex` crate) so trust persistence has no
/// extra dependency.
pub fn hex_encode_32(bytes: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

/// Decode 64 hex chars back into 32 bytes. Tolerates whitespace and
/// either case. Returns None on any malformed input rather than
/// panicking so the CLI can surface a friendly error.
pub fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Minimal glob: "*" matches any, "prefix*" / "*suffix" do affix
/// match, anything else is an exact match. Intentionally tiny so the
/// rules in trust.toml stay predictable.
fn glob_match(pat: &str, s: &str) -> bool {
    if pat == "*" {
        return true;
    }
    if let Some(prefix) = pat.strip_suffix('*') {
        return s.starts_with(prefix);
    }
    if let Some(suffix) = pat.strip_prefix('*') {
        return s.ends_with(suffix);
    }
    pat == s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    #[test]
    fn open_policy_allows_unknown_peer() {
        let p = TrustPolicy::allow_all();
        assert_eq!(p.evaluate(&peer(1), "llama3"), TrustDecision::Allow);
    }

    #[test]
    fn locked_policy_denies_unknown_peer() {
        let p = TrustPolicy::deny_all();
        assert!(matches!(
            p.evaluate(&peer(1), "llama3"),
            TrustDecision::Deny(_)
        ));
    }

    #[test]
    fn grant_allows_listed_peer_and_model() {
        let p = TrustPolicy {
            default_allow: false,
            grants: vec![TrustGrant {
                peer: hex_encode_32(&peer(7)),
                models: vec!["llama3".into()],
                rate_per_minute: None,
                expires_at: None,
                note: None,
            }],
        };
        assert_eq!(p.evaluate(&peer(7), "llama3"), TrustDecision::Allow);
        assert!(matches!(
            p.evaluate(&peer(7), "qwen"),
            TrustDecision::Deny(_)
        ));
    }

    #[test]
    fn empty_models_means_revoked() {
        let p = TrustPolicy {
            default_allow: true,
            grants: vec![TrustGrant {
                peer: hex_encode_32(&peer(9)),
                models: vec![],
                rate_per_minute: None,
                expires_at: None,
                note: None,
            }],
        };
        assert!(matches!(
            p.evaluate(&peer(9), "llama3"),
            TrustDecision::Deny(_)
        ));
    }

    #[test]
    fn expired_grant_is_denied() {
        let p = TrustPolicy {
            default_allow: false,
            grants: vec![TrustGrant {
                peer: hex_encode_32(&peer(1)),
                models: vec!["*".into()],
                rate_per_minute: None,
                expires_at: Some(1),
                note: None,
            }],
        };
        assert!(matches!(
            p.evaluate(&peer(1), "llama3"),
            TrustDecision::Deny(_)
        ));
    }

    #[test]
    fn glob_patterns_match() {
        assert!(glob_match("*", "anything"));
        assert!(glob_match("llama*", "llama3:8b"));
        assert!(!glob_match("llama*", "qwen"));
        assert!(glob_match("*-instruct", "mistral-instruct"));
        assert!(!glob_match("*-instruct", "mistral-base"));
        assert!(glob_match("exact", "exact"));
        assert!(!glob_match("exact", "other"));
    }

    #[test]
    fn hex_round_trips() {
        let k = [0xab; 32];
        let s = hex_encode_32(&k);
        assert_eq!(s.len(), 64);
        assert_eq!(hex_decode_32(&s).unwrap(), k);
    }

    #[test]
    fn hex_decode_rejects_bad_input() {
        assert!(hex_decode_32("xyz").is_none());
        assert!(hex_decode_32("zz").is_none());
        assert!(hex_decode_32(&"g".repeat(64)).is_none());
    }

    #[test]
    fn rate_limiter_allows_until_bucket_empty() {
        let r = RateLimiter::new();
        // 60/min = 1 token immediately available + refill at 1/sec.
        for _ in 0..60 {
            assert!(r.try_acquire(&peer(1), 60));
        }
        // 61st request in the same instant should be denied.
        assert!(!r.try_acquire(&peer(1), 60));
    }

    #[test]
    fn rate_limiter_zero_cap_denies() {
        let r = RateLimiter::new();
        assert!(!r.try_acquire(&peer(1), 0));
    }

    #[test]
    fn policy_round_trips_through_toml() {
        let p = TrustPolicy {
            default_allow: false,
            grants: vec![TrustGrant {
                peer: hex_encode_32(&peer(0xcc)),
                models: vec!["llama*".into(), "qwen2".into()],
                rate_per_minute: Some(120),
                expires_at: Some(1_900_000_000),
                note: Some("workstation".into()),
            }],
        };
        let s = toml::to_string_pretty(&p).unwrap();
        let back: TrustPolicy = toml::from_str(&s).unwrap();
        assert!(!back.default_allow);
        assert_eq!(back.grants.len(), 1);
        assert_eq!(back.grants[0].models, vec!["llama*", "qwen2"]);
        assert_eq!(back.grants[0].rate_per_minute, Some(120));
    }

    #[test]
    fn rate_limit_lookup_returns_per_peer_cap() {
        let p = TrustPolicy {
            default_allow: true,
            grants: vec![TrustGrant {
                peer: hex_encode_32(&peer(0x42)),
                models: vec!["*".into()],
                rate_per_minute: Some(30),
                expires_at: None,
                note: None,
            }],
        };
        assert_eq!(p.rate_limit_for(&peer(0x42)), Some(30));
        assert_eq!(p.rate_limit_for(&peer(0x43)), None);
    }
}

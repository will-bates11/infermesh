//! Per-peer authorization policy for relay requests.
//!
//! A `TrustPolicy` decides, for each (peer, model) pair, whether the
//! peer is allowed to issue a relay request through this node. It is
//! persisted as `trust.toml` alongside the daemon's data directory and
//! can be edited by hand or via the `infermesh trust` subcommand.
//!
//! Defaults are open: a node with no `trust.toml` keeps the historical
//! "any connected peer can use any model" behavior so existing LAN
//! deployments do not silently lock out their own peers when they
//! upgrade. To harden, set `default_allow = false` and list explicit
//! grants.
//!
//! Rate limiting is per-peer. A peer's bucket refills at
//! `rate_per_minute / 60` tokens per second up to a cap of
//! `rate_per_minute` tokens. Bucket state lives in memory but is
//! optionally snapshotted to `rate_limiter.json` and restored on
//! startup (see [`RateLimiter`]), so consumed-token state survives a
//! daemon restart rather than resetting the cap on every bounce.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    /// shape produced by `infermesh trust revoke`.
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

    /// Whether this peer may ask the node to download a model
    /// (`infermesh models pull`). A pull writes to this node's disk, which is
    /// a stronger capability than running inference, so it is never implied:
    /// not by `default_allow`, and not by a grant that only lists models.
    /// Absent means no. The model being pulled must also match `models`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_pull: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Outcome of a policy check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustDecision {
    Allow,
    /// Caller should refuse the request. Carries a human-readable
    /// reason that ends up in the responder's logs.
    Deny(String),
}

/// Error returned by [`TrustPolicy::load`]. A missing `trust.toml` is not an
/// error (the open default applies, by design); a present-but-unreadable or
/// malformed file is, so a typo cannot silently fall back to allow-all and
/// undo an operator's restrictions.
#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    #[error("failed to read trust policy {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to parse trust policy {path}: {source}")]
    Parse {
        path: String,
        source: toml::de::Error,
    },
    /// A grant's `peer` is not a 64-character hex key. The offending value is
    /// deliberately not echoed: it is attacker-influenced text that would be
    /// written straight to a terminal, and the index is enough to find it.
    #[error("trust policy {path}: grant #{index} has an invalid peer key (expected 64 hex chars)")]
    InvalidPeerKey { path: String, index: usize },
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

    /// Load `trust.toml` from the data directory.
    ///
    /// Fails **closed**: a missing file yields the open default (so upgrading
    /// nodes do not lock out existing peers), but a file that exists and
    /// cannot be read or parsed returns an error instead of silently
    /// reverting to allow-all and discarding the operator's restrictions.
    pub fn load(data_dir: &Path) -> Result<Self, TrustError> {
        let path = Self::default_path(data_dir);
        let content = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(TrustError::Io {
                    path: path.display().to_string(),
                    source,
                });
            }
        };
        let policy: Self = toml::from_str(&content).map_err(|source| TrustError::Parse {
            path: path.display().to_string(),
            source,
        })?;
        // `upsert_grant` validates keys on the API path, but a hand-edited or
        // restored file bypasses that, and the value flows on to `/v1/trust`
        // and into the dashboard. Reject the file rather than dropping the bad
        // grant: an empty-models grant is a *revocation*, so silently skipping
        // one would widen access instead of narrowing it.
        for (index, grant) in policy.grants.iter().enumerate() {
            if hex_decode_32(&grant.peer).is_none() {
                return Err(TrustError::InvalidPeerKey {
                    path: path.display().to_string(),
                    index,
                });
            }
        }
        Ok(policy)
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

    /// Whether the policy lets `peer` use anything at all: it has a live grant
    /// naming at least one model, or it has no entry and the default allows.
    /// Used to decide what a peer may be told about this node beyond models,
    /// such as who else is connected to it.
    pub fn admits(&self, peer: &[u8; 32]) -> bool {
        let peer_hex = hex_encode_32(peer);
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        match self
            .grants
            .iter()
            .find(|g| g.peer.eq_ignore_ascii_case(&peer_hex))
        {
            Some(grant) => {
                !grant.models.is_empty() && grant.expires_at.is_none_or(|exp| exp > now_secs)
            }
            None => self.default_allow,
        }
    }

    /// Decide whether `peer` may have this node download `model`.
    ///
    /// Stricter than [`Self::evaluate`] in one way that matters: there is no
    /// fall-through to `default_allow`. A pull is only ever permitted by an
    /// entry for that peer that is unexpired, sets `allow_pull`, and lists a
    /// pattern matching the model. The reasons are distinct so an operator
    /// reading the log can tell a missing permission from a model mismatch.
    pub fn evaluate_pull(&self, peer: &[u8; 32], model: &str) -> TrustDecision {
        let peer_hex = hex_encode_32(peer);
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let Some(grant) = self
            .grants
            .iter()
            .find(|g| g.peer.eq_ignore_ascii_case(&peer_hex))
        else {
            return TrustDecision::Deny(
                "pull requires an explicit grant with allow_pull; peer has no grant".into(),
            );
        };
        if let Some(exp) = grant.expires_at
            && exp <= now_secs
        {
            return TrustDecision::Deny("grant expired".into());
        }
        if !grant.allow_pull {
            return TrustDecision::Deny("peer's grant does not include allow_pull".into());
        }
        if grant.models.iter().any(|pat| glob_match(pat, model)) {
            TrustDecision::Allow
        } else {
            TrustDecision::Deny(format!("model '{model}' not allowed for peer"))
        }
    }

    /// Upsert a grant for `peer` (64 lowercase hex), replacing any existing
    /// entry for that peer. Shared by the `infermesh trust add` CLI and the
    /// admin API so both apply identical validation and canonicalization.
    /// Returns an error string if the key is not 64 hex chars.
    pub fn upsert_grant(
        &mut self,
        peer: &str,
        models: Vec<String>,
        rate_per_minute: Option<u32>,
        expires_at: Option<u64>,
        note: Option<String>,
        allow_pull: bool,
    ) -> Result<(), String> {
        if hex_decode_32(peer).is_none() {
            return Err("invalid peer key: expected 64 lowercase hex chars".into());
        }
        self.grants.retain(|g| !g.peer.eq_ignore_ascii_case(peer));
        self.grants.push(TrustGrant {
            peer: peer.to_ascii_lowercase(),
            models,
            rate_per_minute,
            expires_at,
            note,
            allow_pull,
        });
        Ok(())
    }

    /// Revoke `peer` by replacing its entry with an explicit deny-all grant,
    /// so future relay attempts get "peer explicitly revoked" rather than
    /// falling through to `default_allow`. Returns an error string if the key
    /// is malformed.
    pub fn revoke_peer(&mut self, peer: &str) -> Result<(), String> {
        let key = hex_decode_32(peer)
            .ok_or_else(|| "invalid peer key: expected 64 lowercase hex chars".to_string())?;
        let canon = hex_encode_32(&key);
        self.grants.retain(|g| !g.peer.eq_ignore_ascii_case(&canon));
        self.grants.push(TrustGrant {
            peer: canon,
            models: Vec::new(),
            rate_per_minute: None,
            expires_at: None,
            note: Some("revoked".into()),
            allow_pull: false,
        });
        Ok(())
    }

    /// Delete `peer`'s entry outright, so the peer is judged by
    /// `default_allow` again. This is the opposite of [`Self::revoke_peer`],
    /// which leaves a deny-all entry behind. Returns whether an entry existed,
    /// so callers can report a no-op instead of claiming a change, or an error
    /// string if the key is malformed.
    pub fn remove_grant(&mut self, peer: &str) -> Result<bool, String> {
        let key = hex_decode_32(peer)
            .ok_or_else(|| "invalid peer key: expected 64 lowercase hex chars".to_string())?;
        let canon = hex_encode_32(&key);
        let before = self.grants.len();
        self.grants.retain(|g| !g.peer.eq_ignore_ascii_case(&canon));
        Ok(self.grants.len() != before)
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
///
/// State is in-memory but optionally snapshotted to disk so the bucket
/// survives daemon restarts (otherwise an attacker could just send
/// SIGTERM-then-resume to bypass the cap). Snapshots use wall-clock
/// `last_refill` so the math reloads against `SystemTime::now()` after
/// a restart.
#[derive(Default)]
pub struct RateLimiter {
    state: Mutex<HashMap<[u8; 32], BucketState>>,
    /// On-disk snapshot location. None means in-memory only (tests).
    path: Option<PathBuf>,
    /// Set true whenever a bucket is mutated so a periodic flush can
    /// skip writes when nothing changed.
    dirty: AtomicBool,
}

struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

#[derive(Serialize, Deserialize, Default)]
struct RateLimiterSnapshot {
    /// Wall-clock seconds at which this snapshot was written. Used on load
    /// as an upper bound for each entry's `last_refill_unix_secs`: a bucket
    /// cannot have been refilled after the snapshot recording it was written,
    /// so a value past this one is treated as clock skew and clamped.
    written_at_unix_secs: u64,
    /// Per-peer entries keyed by 64-hex pubkey for human inspection.
    entries: HashMap<String, BucketSnapshot>,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
struct BucketSnapshot {
    tokens: f64,
    /// Wall-clock seconds at which this peer's bucket was last refilled.
    last_refill_unix_secs: u64,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Standard on-disk snapshot filename inside the data directory.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("rate_limiter.json")
    }

    /// Construct a limiter persisted at `path`, hydrating from any
    /// existing snapshot. Returns an in-memory limiter when `path` is
    /// None or the file is missing / malformed.
    pub fn load_or_new(path: Option<PathBuf>) -> Self {
        let Some(path) = path else {
            return Self::new();
        };
        let state = match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str::<RateLimiterSnapshot>(&s) {
                Ok(snap) => hydrate_state(snap),
                Err(e) => {
                    eprintln!(
                        "warning: failed to parse {} ({e}); starting fresh",
                        path.display()
                    );
                    HashMap::new()
                }
            },
            Err(_) => HashMap::new(),
        };
        Self {
            state: Mutex::new(state),
            path: Some(path),
            dirty: AtomicBool::new(false),
        }
    }

    /// Atomically (write-tmp + rename) snapshot the current state. Cheap
    /// no-op when constructed via `new()` (no path).
    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let now_instant = Instant::now();
        let snap = {
            let state = self.state.lock();
            let entries = state
                .iter()
                .map(|(key, bucket)| {
                    let secs_ago = now_instant.duration_since(bucket.last_refill).as_secs();
                    (
                        hex_encode_32(key),
                        BucketSnapshot {
                            tokens: bucket.tokens,
                            last_refill_unix_secs: now_secs.saturating_sub(secs_ago),
                        },
                    )
                })
                .collect();
            RateLimiterSnapshot {
                written_at_unix_secs: now_secs,
                entries,
            }
        };
        let bytes = serde_json::to_vec_pretty(&snap).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Pull-and-clear the dirty flag. Used by the periodic flush task
    /// so it can skip writes when no buckets were touched since the
    /// last save.
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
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

        let admitted = if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        };
        self.dirty.store(true, Ordering::Relaxed);
        admitted
    }
}

/// Convert a deserialized snapshot back into live BucketState by mapping
/// each peer's `last_refill_unix_secs` to an `Instant` relative to now.
/// Each refill time is first clamped to the snapshot's `written_at` (a
/// bucket cannot have been refilled after the snapshot was written, so a
/// later value is clock skew and would otherwise let a spent bucket
/// masquerade as freshly refilled). Values from the future relative to now
/// (clock went backward) collapse to `now`; values older than 24h are
/// dropped since the bucket would be fully refilled by now anyway.
fn hydrate_state(snap: RateLimiterSnapshot) -> HashMap<[u8; 32], BucketState> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let now_instant = Instant::now();
    let written_at = snap.written_at_unix_secs;
    let mut out = HashMap::with_capacity(snap.entries.len());
    for (hex, bucket) in snap.entries {
        let Some(key) = hex_decode_32(&hex) else {
            continue;
        };
        let last_refill_secs = bucket.last_refill_unix_secs.min(written_at);
        let secs_ago = now_secs.saturating_sub(last_refill_secs);
        if secs_ago > 24 * 3600 {
            continue;
        }
        let last_refill = now_instant
            .checked_sub(Duration::from_secs(secs_ago))
            .unwrap_or(now_instant);
        out.insert(
            key,
            BucketState {
                tokens: bucket.tokens,
                last_refill,
            },
        );
    }
    out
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
    // `s.len()` is the byte length; require ASCII so a 64-*byte* string of
    // multibyte UTF-8 cannot pass the gate and then panic on a 2-byte slice
    // that lands on a non-char boundary.
    if s.len() != 64 || !s.is_ascii() {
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
                allow_pull: false,
            }],
        };
        assert_eq!(p.evaluate(&peer(7), "llama3"), TrustDecision::Allow);
        assert!(matches!(
            p.evaluate(&peer(7), "qwen"),
            TrustDecision::Deny(_)
        ));
    }

    #[test]
    fn removing_a_grant_returns_the_peer_to_the_default() {
        let key = hex_encode_32(&peer(9));
        for default_allow in [true, false] {
            let mut p = TrustPolicy {
                default_allow,
                grants: vec![],
            };
            p.revoke_peer(&key).unwrap();
            assert!(matches!(
                p.evaluate(&peer(9), "llama3"),
                TrustDecision::Deny(_)
            ));

            // Uppercase input addresses the same entry.
            assert_eq!(p.remove_grant(&key.to_uppercase()), Ok(true));
            assert!(p.grants.is_empty());
            assert_eq!(
                matches!(p.evaluate(&peer(9), "llama3"), TrustDecision::Allow),
                default_allow,
                "after removal the peer follows default_allow={default_allow}"
            );
        }
    }

    #[test]
    fn removing_an_unknown_peer_is_reported_and_touches_nothing() {
        let mut p = TrustPolicy::allow_all();
        p.upsert_grant(
            &hex_encode_32(&peer(1)),
            vec!["llama*".into()],
            None,
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(p.remove_grant(&hex_encode_32(&peer(2))), Ok(false));
        assert_eq!(p.grants.len(), 1);
    }

    #[test]
    fn removing_with_a_malformed_key_is_an_error() {
        let mut p = TrustPolicy::allow_all();
        assert!(p.remove_grant("nothex").is_err());
    }

    fn pull_policy(default_allow: bool, grants: Vec<TrustGrant>) -> TrustPolicy {
        TrustPolicy {
            default_allow,
            grants,
        }
    }

    fn pull_grant(byte: u8, models: &[&str], allow_pull: bool) -> TrustGrant {
        TrustGrant {
            peer: hex_encode_32(&peer(byte)),
            models: models.iter().map(|m| m.to_string()).collect(),
            rate_per_minute: None,
            expires_at: None,
            note: None,
            allow_pull,
        }
    }

    #[test]
    fn admits_follows_the_grant_when_there_is_one_and_the_default_otherwise() {
        assert!(pull_policy(true, vec![]).admits(&peer(1)));
        assert!(!pull_policy(false, vec![]).admits(&peer(1)));
        // A grant decides for its peer whatever the default says.
        assert!(pull_policy(false, vec![pull_grant(1, &["llama*"], false)]).admits(&peer(1)));
        assert!(!pull_policy(true, vec![pull_grant(1, &[], false)]).admits(&peer(1)));
        let mut expired = pull_grant(1, &["*"], false);
        expired.expires_at = Some(1);
        assert!(!pull_policy(true, vec![expired]).admits(&peer(1)));
    }

    #[test]
    fn pull_is_never_granted_by_the_default() {
        // The open default lets an unknown peer run inference and nothing more.
        let p = pull_policy(true, vec![]);
        assert_eq!(p.evaluate(&peer(1), "llama3"), TrustDecision::Allow);
        assert!(matches!(
            p.evaluate_pull(&peer(1), "llama3"),
            TrustDecision::Deny(_)
        ));
    }

    #[test]
    fn pull_needs_the_permission_not_just_a_model_grant() {
        let p = pull_policy(true, vec![pull_grant(1, &["*"], false)]);
        assert_eq!(p.evaluate(&peer(1), "llama3"), TrustDecision::Allow);
        match p.evaluate_pull(&peer(1), "llama3") {
            TrustDecision::Deny(why) => assert!(why.contains("allow_pull"), "{why}"),
            TrustDecision::Allow => panic!("a grant without allow_pull must not permit a pull"),
        }
    }

    #[test]
    fn pull_permission_is_scoped_to_the_granted_models_and_peer() {
        let p = pull_policy(false, vec![pull_grant(1, &["llama*"], true)]);
        assert_eq!(p.evaluate_pull(&peer(1), "llama3"), TrustDecision::Allow);
        assert!(matches!(
            p.evaluate_pull(&peer(1), "mistral"),
            TrustDecision::Deny(_)
        ));
        // Someone else's permission is not this peer's.
        assert!(matches!(
            p.evaluate_pull(&peer(2), "llama3"),
            TrustDecision::Deny(_)
        ));
    }

    #[test]
    fn pull_permission_expires_and_is_dropped_by_revoke() {
        let mut expired = pull_grant(1, &["*"], true);
        expired.expires_at = Some(1);
        let p = pull_policy(true, vec![expired]);
        assert!(matches!(
            p.evaluate_pull(&peer(1), "llama3"),
            TrustDecision::Deny(_)
        ));

        let mut p = pull_policy(true, vec![pull_grant(1, &["*"], true)]);
        p.revoke_peer(&hex_encode_32(&peer(1))).unwrap();
        assert!(matches!(
            p.evaluate_pull(&peer(1), "llama3"),
            TrustDecision::Deny(_)
        ));
    }

    #[test]
    fn allow_pull_is_absent_from_the_file_unless_set_and_defaults_to_no() {
        let without =
            toml::to_string(&pull_policy(true, vec![pull_grant(1, &["*"], false)])).unwrap();
        assert!(!without.contains("allow_pull"), "{without}");
        let with = toml::to_string(&pull_policy(true, vec![pull_grant(1, &["*"], true)])).unwrap();
        assert!(with.contains("allow_pull = true"), "{with}");
        // A file written before the field existed grants no pull.
        let parsed: TrustPolicy = toml::from_str(&without).unwrap();
        assert!(!parsed.grants[0].allow_pull);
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
                allow_pull: false,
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
                allow_pull: false,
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
    fn hex_decode_rejects_non_ascii_without_panicking() {
        // A 3-byte char followed by ASCII: 64 bytes total (so the old byte-length
        // gate passed), but slicing 2-byte windows would cut a non-char boundary
        // and panic. Must return None instead.
        let s = format!("\u{20ac}{}", "a".repeat(61)); // '€' is 3 bytes
        assert_eq!(s.len(), 64);
        assert!(!s.is_ascii());
        assert!(hex_decode_32(&s).is_none());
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
                allow_pull: false,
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
    fn load_missing_file_yields_open_default() {
        let dir = tempfile::tempdir().unwrap();
        let p = TrustPolicy::load(dir.path()).unwrap();
        assert!(p.default_allow, "absent trust.toml keeps the open default");
    }

    #[test]
    fn load_malformed_file_fails_closed() {
        // A typo must NOT silently fall back to allow-all and undo the
        // operator's restrictions.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            TrustPolicy::default_path(dir.path()),
            "default_allow = this is not valid toml",
        )
        .unwrap();
        assert!(matches!(
            TrustPolicy::load(dir.path()),
            Err(TrustError::Parse { .. })
        ));
    }

    #[test]
    fn load_rejects_a_grant_whose_peer_is_not_hex() {
        // The API path validates keys, but a hand-edited or restored file did
        // not, and the value flows on to /v1/trust and into the dashboard.
        // This exact payload broke out of an HTML attribute there.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            TrustPolicy::default_path(dir.path()),
            "default_allow = true\n\n[[grants]]\npeer = \"aa\\\" onmouseover=\\\"alert(1)\"\nmodels = [\"*\"]\n",
        )
        .unwrap();
        assert!(matches!(
            TrustPolicy::load(dir.path()),
            Err(TrustError::InvalidPeerKey { index: 0, .. })
        ));
    }

    #[test]
    fn load_rejects_rather_than_skips_so_revocations_cannot_be_dropped() {
        // Grant 0 is a valid revocation (empty models). Grant 1 is malformed.
        // Skipping the bad one would keep the file loadable but must never be
        // the behaviour, because skipping a *revocation* would widen access.
        let dir = tempfile::tempdir().unwrap();
        let good = "11".repeat(32);
        std::fs::write(
            TrustPolicy::default_path(dir.path()),
            format!(
                "default_allow = true\n\n[[grants]]\npeer = \"{good}\"\nmodels = []\n\n\
                 [[grants]]\npeer = \"nothex\"\nmodels = [\"*\"]\n"
            ),
        )
        .unwrap();
        assert!(matches!(
            TrustPolicy::load(dir.path()),
            Err(TrustError::InvalidPeerKey { index: 1, .. })
        ));
    }

    #[test]
    fn load_accepts_valid_hex_grants() {
        let dir = tempfile::tempdir().unwrap();
        let key = "ab".repeat(32);
        std::fs::write(
            TrustPolicy::default_path(dir.path()),
            format!(
                "default_allow = false\n\n[[grants]]\npeer = \"{key}\"\nmodels = [\"llama*\"]\n"
            ),
        )
        .unwrap();
        let p = TrustPolicy::load(dir.path()).unwrap();
        assert_eq!(p.grants.len(), 1);
        assert_eq!(p.grants[0].peer, key);
    }

    #[test]
    fn load_reads_a_restrictive_policy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            TrustPolicy::default_path(dir.path()),
            "default_allow = false\n",
        )
        .unwrap();
        let p = TrustPolicy::load(dir.path()).unwrap();
        assert!(!p.default_allow);
    }

    #[test]
    fn rate_limiter_persists_consumed_tokens_across_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = RateLimiter::default_path(dir.path());

        // Burn 5 tokens out of 10, snapshot.
        let rl1 = RateLimiter::load_or_new(Some(path.clone()));
        for _ in 0..5 {
            assert!(rl1.try_acquire(&peer(1), 10));
        }
        rl1.save().unwrap();

        // Reload: the saved bucket retains its 5 remaining tokens (give
        // or take negligible refill from the millis between save+load).
        let rl2 = RateLimiter::load_or_new(Some(path));
        let mut admitted = 0;
        for _ in 0..6 {
            if rl2.try_acquire(&peer(1), 10) {
                admitted += 1;
            }
        }
        assert!(
            (5..=6).contains(&admitted),
            "expected ~5 remaining tokens after reload, got {admitted}",
        );
    }

    #[test]
    fn rate_limiter_clamps_future_last_refill_to_snapshot_write_time() {
        // A spent bucket whose last_refill is corrupted far into the future
        // (clock skew or a hand-edited file) must not masquerade as freshly
        // refilled on load. The snapshot's write time bounds how recent the
        // refill can be, so the elapsed time since the snapshot was written
        // still applies and the bucket refills normally.
        let dir = tempfile::tempdir().unwrap();
        let path = RateLimiter::default_path(dir.path());
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Written ~2 minutes ago; the peer entry has 0 tokens and a refill
        // timestamp 1,000,000s in the future.
        let json = format!(
            r#"{{"written_at_unix_secs":{},"entries":{{"{}":{{"tokens":0.0,"last_refill_unix_secs":{}}}}}}}"#,
            now - 120,
            hex_encode_32(&peer(7)),
            now + 1_000_000,
        );
        std::fs::write(&path, json).unwrap();

        let rl = RateLimiter::load_or_new(Some(path));
        // Clamped to the write time, ~120s of refill at 60/min brings the
        // bucket back to full, so the first acquire succeeds. Without the
        // clamp the future timestamp would collapse to `now` with 0 tokens
        // and this request would be denied.
        assert!(rl.try_acquire(&peer(7), 60));
    }

    #[test]
    fn rate_limiter_take_dirty_clears_after_read() {
        let rl = RateLimiter::new();
        assert!(!rl.take_dirty(), "fresh limiter must be clean");
        rl.try_acquire(&peer(1), 10);
        assert!(rl.take_dirty(), "acquire must dirty the limiter");
        assert!(!rl.take_dirty(), "second read must come back clean");
    }

    #[test]
    fn rate_limiter_in_memory_save_is_noop() {
        // No path -> save() must not error, no file is created.
        let rl = RateLimiter::new();
        rl.try_acquire(&peer(1), 10);
        rl.save().unwrap();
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
                allow_pull: false,
            }],
        };
        assert_eq!(p.rate_limit_for(&peer(0x42)), Some(30));
        assert_eq!(p.rate_limit_for(&peer(0x43)), None);
    }
}

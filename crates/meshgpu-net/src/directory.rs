//! Peer-discovery directory service.
//!
//! A meshgpu node that opts into directory mode (via `Mesh::enable_directory`)
//! accepts REGISTER and LOOKUP messages over a new "directory" stream kind.
//!
//! REGISTER lets a peer announce "I am <public_key>, reachable at
//! <observed_addr>, valid for <ttl_seconds>". The directory records the
//! announcement and forgets it after the TTL.
//!
//! LOOKUP lets another peer ask "what is the latest observed address for
//! <public_key>?" The directory returns either Hit{addr} or Miss.
//!
//! This solves two real problems in cross-network deployments:
//!
//!   1. Dynamic public IPs: home/cellular links rotate addresses on
//!      reconnect. peers.json captures the address at first contact and
//!      stales out. A periodically-refreshed registration on a public
//!      rendezvous keeps the mesh-wide view fresh.
//!
//!   2. Out-of-band discovery: a new peer joining the mesh only needs an
//!      invite for one node (the rendezvous-running one). Once registered,
//!      everyone else can find them by public key.
//!
//! What this does NOT solve, by itself, is full NAT traversal when both
//! peers are behind symmetric NAT — the looked-up address is reachable
//! only if the registering peer is on a public IP or has port-forwarded
//! its mesh port. Hole punching is a follow-up; the directory protocol
//! is intentionally shaped so a future "punch hint" message slots into
//! the same enum without breaking compatibility.

use crate::relay::{KIND_DIRECTORY, KIND_PUNCH_HINT};
use meshgpu_core::trust::RateLimiter;
use parking_lot::RwLock;
use quinn::SendStream;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum DirectoryError {
    #[error("Connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("Write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("Read error: {0}")]
    ReadToEnd(#[from] quinn::ReadToEndError),
    #[error("Stream closed: {0}")]
    ClosedStream(#[from] quinn::ClosedStream),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Directory rejected request: {0}")]
    Rejected(String),
    #[error("Peer not found in directory")]
    NotFound,
}

/// On-wire request shape. Every directory stream sends exactly one of
/// these as its first JSON line, then closes the send side; the
/// directory replies with a single `DirectoryResponse` on the recv side
/// and closes.
///
/// The `kind` discriminator matches the rest of the mesh protocol so the
/// receiver's stream classifier dispatches without ambiguity.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirectoryRequest {
    #[serde(default = "default_kind")]
    pub kind: String,
    pub op: DirectoryOp,
    /// Subject of the request: the registrant's own key for Register, the
    /// queried key for Lookup.
    pub public_key: [u8; 32],
    /// Only used by Register: how long the directory should consider this
    /// entry live without a refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u32>,
    /// Only used by Register: the registrant's *advertised* listen port.
    /// The directory pairs this with the connection's remote IP to form
    /// the address it hands out on lookup. This lets a registrant behind
    /// a stable NAT port-forward declare its forwarded port even when
    /// the kernel-observed remote port (the ephemeral source port of the
    /// registering connection) is different.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_port: Option<u16>,
}

fn default_kind() -> String {
    KIND_DIRECTORY.to_string()
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryOp {
    Register,
    Lookup,
    /// "I want to connect to <public_key>; broker the introduction."
    /// The directory looks the target up, pushes a PunchHint to the
    /// target via the target's existing registered connection, then
    /// returns a ConnectInitiated response carrying the target's
    /// observed address. The requester is expected to immediately
    /// call connect_with on that address. Both peers should then be
    /// sending outbound QUIC Initials toward each other, which opens
    /// their respective NAT bindings.
    RequestConnect,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum DirectoryResponse {
    /// Register succeeded; the directory will keep the entry for
    /// `effective_ttl_seconds`. Clients should re-register before that
    /// expires.
    Registered { effective_ttl_seconds: u32 },
    /// Lookup succeeded; `addr` is the latest known address.
    Hit { addr: String },
    /// Lookup found no entry (or it expired).
    Miss,
    /// RequestConnect succeeded. `target_addr` is the address the
    /// requester should immediately try to dial. The target has
    /// (just) been told about the requester via a PunchHint pushed on
    /// its existing connection, so both sides should be initiating
    /// outbound roughly simultaneously.
    ConnectInitiated { target_addr: String },
    /// The directory rejected the request. `reason` is human-readable.
    Error { reason: String },
}

/// Push message from a directory to a registered peer, asking that peer
/// to expect an inbound connection from `requester_public_key` at
/// `requester_addr`. The receiving peer should:
///   1. Add `requester_public_key` to its trusted-keys set so its TLS
///      verifier admits the upcoming handshake even under `--no-tofu`.
///   2. Initiate its own outbound `connect_with(requester_addr)` to
///      open its NAT binding. The handshake that completes first wins;
///      the other side's stale connect attempt times out.
///
/// Unlike DirectoryRequest, PunchHint moves rendezvous -> peer rather
/// than peer -> rendezvous. It uses the dedicated KIND_PUNCH_HINT
/// stream kind so the receiver dispatches it via a different handler.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PunchHint {
    #[serde(default = "default_punch_hint_kind")]
    pub kind: String,
    pub requester_public_key: [u8; 32],
    pub requester_addr: String,
}

fn default_punch_hint_kind() -> String {
    KIND_PUNCH_HINT.to_string()
}

impl PunchHint {
    pub fn new(requester_public_key: [u8; 32], requester_addr: std::net::SocketAddr) -> Self {
        Self {
            kind: KIND_PUNCH_HINT.to_string(),
            requester_public_key,
            requester_addr: requester_addr.to_string(),
        }
    }
}

/// Default and ceiling TTLs in seconds. A client asking for a longer TTL
/// is clamped; one asking for zero (or omitting it) gets the default.
const DEFAULT_TTL_SECONDS: u32 = 300;
const MAX_TTL_SECONDS: u32 = 3600;

/// Per-requester directory operation budget, in requests per minute. Every
/// directory stream (REGISTER / LOOKUP / RequestConnect) consumes one token
/// from the requester's bucket; when the bucket is empty the directory
/// answers `Error` instead of doing work. This caps the rate at which any
/// single connected peer can drive registry churn or PunchHint pushes.
const DIRECTORY_RATE_PER_MINUTE: u32 = 60;

/// Hard ceiling on the number of live registry entries. With per-cert
/// REGISTER (a peer may only register its own key) this is bounded by the
/// number of distinct peers, but the cap is a backstop against memory
/// exhaustion if that invariant ever regresses. New registrations beyond
/// the cap are rejected after an inline prune of expired entries.
const MAX_REGISTRY_ENTRIES: usize = 4096;

/// In-memory registry. Keyed by public key; values carry the address and
/// the wall-clock instant at which the entry expires.
#[derive(Debug, Default)]
pub struct DirectoryRegistry {
    entries: RwLock<HashMap<[u8; 32], DirectoryEntry>>,
}

#[derive(Debug, Clone)]
struct DirectoryEntry {
    addr: SocketAddr,
    expires_at: Instant,
}

impl DirectoryRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record (or refresh) a registration. Returns `false` without
    /// inserting when the registry is at `MAX_REGISTRY_ENTRIES` and the
    /// key is new even after reclaiming expired entries; refreshing an
    /// existing key always succeeds.
    pub fn register(&self, public_key: [u8; 32], addr: SocketAddr, ttl: Duration) -> bool {
        let now = Instant::now();
        let mut entries = self.entries.write();
        if !entries.contains_key(&public_key) && entries.len() >= MAX_REGISTRY_ENTRIES {
            // At capacity with a new key: reclaim expired entries before
            // giving up, so a registry full of stale entries still admits
            // fresh registrants.
            entries.retain(|_, e| e.expires_at > now);
            if entries.len() >= MAX_REGISTRY_ENTRIES {
                return false;
            }
        }
        entries.insert(
            public_key,
            DirectoryEntry {
                addr,
                expires_at: now + ttl,
            },
        );
        true
    }

    /// Look up a peer. Returns Some(addr) only if an entry exists and is
    /// not expired; the expired entry is also removed as a side effect.
    pub fn lookup(&self, public_key: &[u8; 32]) -> Option<SocketAddr> {
        let now = Instant::now();
        // Fast path with the read lock first.
        if let Some(entry) = self.entries.read().get(public_key)
            && entry.expires_at > now
        {
            return Some(entry.addr);
        }
        // Expired or missing: take the write lock and clean up.
        let mut entries = self.entries.write();
        if let Some(entry) = entries.get(public_key) {
            if entry.expires_at <= now {
                entries.remove(public_key);
            } else {
                return Some(entry.addr);
            }
        }
        None
    }

    /// Drop all expired entries. Called periodically to bound memory.
    pub fn prune(&self) -> usize {
        let now = Instant::now();
        let mut entries = self.entries.write();
        let before = entries.len();
        entries.retain(|_, e| e.expires_at > now);
        before - entries.len()
    }

    pub fn size(&self) -> usize {
        self.entries.read().len()
    }
}

/// Look up the open QUIC connection the rendezvous holds to a registered
/// peer (the connection on which they sent their Register). Returns None
/// if the target is not in the peers map or has no live connection.
///
/// `PunchPusher` is the callback the directory uses to actually push a
/// PunchHint to that peer. The directory module doesn't depend on Mesh
/// directly; instead Mesh hands in a closure that resolves a pubkey to
/// a connection so the protocol logic stays testable in isolation.
pub type PunchPusher =
    std::sync::Arc<dyn Fn(&[u8; 32]) -> Option<quinn::Connection> + Send + Sync + 'static>;

/// Handle one inbound directory stream from a connected peer.
///
/// * `remote_addr` is what the QUIC endpoint observed as the peer's
///   source address; the directory uses (remote_addr.ip,
///   request.listen_port_or_remote_port) as the registered address.
/// * `requester_public_key` is the peer's Ed25519 identity, extracted
///   from the QUIC peer cert by the caller. Every directory operation
///   requires it: REGISTER pins the registered key to it (a peer may
///   only register its own identity), RequestConnect tells the target
///   who is coming so the target can pre-trust the key, and the
///   per-requester rate limiter is keyed on it. `None` means the caller
///   could not extract a peer identity; the request is refused.
/// * `punch_pusher` is consulted only on RequestConnect; it must return
///   the target peer's currently open Connection so the directory can
///   push a PunchHint on it.
/// * `rate_limiter` enforces a per-requester budget (`DIRECTORY_RATE_PER_MINUTE`)
///   across all directory operations so no single peer can drive
///   unbounded registry churn or PunchHint amplification.
pub async fn handle_directory_stream(
    send: SendStream,
    data: &[u8],
    remote_addr: SocketAddr,
    requester_public_key: Option<[u8; 32]>,
    registry: &DirectoryRegistry,
    punch_pusher: Option<&PunchPusher>,
    rate_limiter: &RateLimiter,
) -> Result<(), DirectoryError> {
    // Every directory op is authenticated and rate-limited. Without a
    // cert-derived identity we cannot key the rate limiter or bind a
    // REGISTER to its registrant, so refuse outright rather than fall
    // back to an unauthenticated mode.
    let requester_key = match requester_public_key {
        Some(k) => k,
        None => {
            return write_response(
                send,
                &DirectoryResponse::Error {
                    reason: "directory requests require an authenticated client cert".to_string(),
                },
            )
            .await;
        }
    };

    if !rate_limiter.try_acquire(&requester_key, DIRECTORY_RATE_PER_MINUTE) {
        tracing::warn!(
            requester = %short_fp(&requester_key),
            "directory: rate limited request",
        );
        return write_response(
            send,
            &DirectoryResponse::Error {
                reason: "directory rate limit exceeded".to_string(),
            },
        )
        .await;
    }

    let pos = data.iter().position(|&b| b == b'\n').unwrap_or(data.len());
    let request: DirectoryRequest = serde_json::from_slice(&data[..pos])?;
    let response = match request.op {
        DirectoryOp::Register => handle_register(&request, remote_addr, requester_key, registry),
        DirectoryOp::Lookup => handle_lookup(&request, registry),
        DirectoryOp::RequestConnect => {
            handle_request_connect(
                &request,
                remote_addr,
                requester_key,
                registry,
                punch_pusher,
            )
            .await
        }
    };
    write_response(send, &response).await
}

async fn handle_request_connect(
    req: &DirectoryRequest,
    requester_remote: SocketAddr,
    requester_key: [u8; 32],
    registry: &DirectoryRegistry,
    punch_pusher: Option<&PunchPusher>,
) -> DirectoryResponse {
    // The requester identity is the mTLS-verified cert key resolved by
    // the caller, so the target only ever pre-trusts a key the requester
    // actually proved control of.
    let target_addr = match registry.lookup(&req.public_key) {
        Some(a) => a,
        None => {
            tracing::debug!(
                fingerprint = %short_fp(&req.public_key),
                "directory: request_connect miss"
            );
            return DirectoryResponse::Miss;
        }
    };

    // Push a hint to the target if we have access to its open connection.
    if let Some(pusher) = punch_pusher {
        if let Some(target_conn) = pusher(&req.public_key) {
            let hint = PunchHint {
                kind: KIND_PUNCH_HINT.to_string(),
                requester_public_key: requester_key,
                requester_addr: requester_remote.to_string(),
            };
            if let Err(e) = push_punch_hint(&target_conn, &hint).await {
                tracing::warn!(
                    error = %e,
                    "directory: failed to push punch hint to target"
                );
                // Fall through and still return ConnectInitiated; the
                // requester's outbound may still establish via Quinn's
                // accept loop on the target side.
            } else {
                tracing::info!(
                    target = %short_fp(&req.public_key),
                    requester = %short_fp(&requester_key),
                    requester_addr = %requester_remote,
                    "directory: pushed punch hint"
                );
            }
        } else {
            tracing::debug!(
                fingerprint = %short_fp(&req.public_key),
                "directory: target registered but no open connection to push hint"
            );
        }
    }

    DirectoryResponse::ConnectInitiated {
        target_addr: target_addr.to_string(),
    }
}

async fn push_punch_hint(
    target_conn: &quinn::Connection,
    hint: &PunchHint,
) -> Result<(), DirectoryError> {
    let (mut send, _recv) = target_conn.open_bi().await?;
    let mut bytes = serde_json::to_vec(hint)?;
    bytes.push(b'\n');
    send.write_all(&bytes).await?;
    send.finish()?;
    Ok(())
}

fn handle_register(
    req: &DirectoryRequest,
    remote_addr: SocketAddr,
    requester_key: [u8; 32],
    registry: &DirectoryRegistry,
) -> DirectoryResponse {
    // A peer may only register its own mTLS-verified identity. Accepting
    // an arbitrary body key would let any connected peer poison the
    // registry with a victim key pointed at an address it controls, so
    // that later LOOKUP / RequestConnect hand other peers a redirected
    // address. Bind the entry to the cert key instead.
    if req.public_key != requester_key {
        tracing::warn!(
            requester = %short_fp(&requester_key),
            claimed = %short_fp(&req.public_key),
            "directory: rejecting register for a key that is not the requester's identity",
        );
        return DirectoryResponse::Error {
            reason: "register public_key must match the authenticated client identity".to_string(),
        };
    }

    let ttl_seconds = req
        .ttl_seconds
        .filter(|t| *t > 0)
        .unwrap_or(DEFAULT_TTL_SECONDS)
        .min(MAX_TTL_SECONDS);
    // Prefer the registrant's advertised listen port (their port-forwarded
    // or known-stable mesh port) over the ephemeral source port the
    // directory observed. Falls back to the observed port if none given.
    let port = req.listen_port.unwrap_or_else(|| remote_addr.port());
    let addr = SocketAddr::new(remote_addr.ip(), port);
    if !registry.register(
        requester_key,
        addr,
        Duration::from_secs(ttl_seconds as u64),
    ) {
        tracing::warn!(
            fingerprint = %short_fp(&requester_key),
            "directory: registry at capacity, rejecting registration",
        );
        return DirectoryResponse::Error {
            reason: "directory registry is at capacity".to_string(),
        };
    }
    tracing::debug!(
        fingerprint = %short_fp(&requester_key),
        registered_addr = %addr,
        ttl_seconds,
        "directory: peer registered"
    );
    DirectoryResponse::Registered {
        effective_ttl_seconds: ttl_seconds,
    }
}

fn handle_lookup(req: &DirectoryRequest, registry: &DirectoryRegistry) -> DirectoryResponse {
    match registry.lookup(&req.public_key) {
        Some(addr) => {
            tracing::debug!(
                fingerprint = %short_fp(&req.public_key),
                found = %addr,
                "directory: lookup hit"
            );
            DirectoryResponse::Hit {
                addr: addr.to_string(),
            }
        }
        None => {
            tracing::debug!(
                fingerprint = %short_fp(&req.public_key),
                "directory: lookup miss"
            );
            DirectoryResponse::Miss
        }
    }
}

async fn write_response(
    mut send: SendStream,
    response: &DirectoryResponse,
) -> Result<(), DirectoryError> {
    let mut bytes = serde_json::to_vec(response)?;
    bytes.push(b'\n');
    send.write_all(&bytes).await?;
    send.finish()?;
    Ok(())
}

/// Issue a Register request over an already-open QUIC connection to a
/// directory-enabled peer. Returns the TTL the directory actually
/// granted so the caller can schedule its next refresh.
pub async fn send_register(
    conn: &quinn::Connection,
    public_key: [u8; 32],
    listen_port: Option<u16>,
    ttl_seconds: u32,
) -> Result<u32, DirectoryError> {
    let req = DirectoryRequest {
        kind: KIND_DIRECTORY.to_string(),
        op: DirectoryOp::Register,
        public_key,
        ttl_seconds: Some(ttl_seconds),
        listen_port,
    };
    let resp = round_trip(conn, &req).await?;
    match resp {
        DirectoryResponse::Registered {
            effective_ttl_seconds,
        } => Ok(effective_ttl_seconds),
        DirectoryResponse::Error { reason } => Err(DirectoryError::Rejected(reason)),
        other => Err(DirectoryError::Rejected(format!(
            "unexpected register response: {other:?}"
        ))),
    }
}

/// Ask a rendezvous to broker a connection. Returns the target's
/// current address; the caller should immediately call connect_with on
/// it (the directory has already pushed a punch hint to the target).
///
/// Returns `NotFound` if the target has no live registration.
pub async fn send_request_connect(
    conn: &quinn::Connection,
    target_public_key: [u8; 32],
) -> Result<std::net::SocketAddr, DirectoryError> {
    let req = DirectoryRequest {
        kind: KIND_DIRECTORY.to_string(),
        op: DirectoryOp::RequestConnect,
        public_key: target_public_key,
        ttl_seconds: None,
        listen_port: None,
    };
    let resp = round_trip(conn, &req).await?;
    match resp {
        DirectoryResponse::ConnectInitiated { target_addr } => target_addr
            .parse()
            .map_err(|e: std::net::AddrParseError| DirectoryError::Rejected(e.to_string())),
        DirectoryResponse::Miss => Err(DirectoryError::NotFound),
        DirectoryResponse::Error { reason } => Err(DirectoryError::Rejected(reason)),
        other => Err(DirectoryError::Rejected(format!(
            "unexpected request_connect response: {other:?}"
        ))),
    }
}

/// Issue a Lookup request over an already-open QUIC connection.
pub async fn send_lookup(
    conn: &quinn::Connection,
    public_key: [u8; 32],
) -> Result<SocketAddr, DirectoryError> {
    let req = DirectoryRequest {
        kind: KIND_DIRECTORY.to_string(),
        op: DirectoryOp::Lookup,
        public_key,
        ttl_seconds: None,
        listen_port: None,
    };
    let resp = round_trip(conn, &req).await?;
    match resp {
        DirectoryResponse::Hit { addr } => addr
            .parse()
            .map_err(|e: std::net::AddrParseError| DirectoryError::Rejected(e.to_string())),
        DirectoryResponse::Miss => Err(DirectoryError::NotFound),
        DirectoryResponse::Error { reason } => Err(DirectoryError::Rejected(reason)),
        other => Err(DirectoryError::Rejected(format!(
            "unexpected lookup response: {other:?}"
        ))),
    }
}

async fn round_trip(
    conn: &quinn::Connection,
    req: &DirectoryRequest,
) -> Result<DirectoryResponse, DirectoryError> {
    let (mut send, mut recv) = conn.open_bi().await?;
    let mut bytes = serde_json::to_vec(req)?;
    bytes.push(b'\n');
    send.write_all(&bytes).await?;
    send.finish()?;
    let data = recv.read_to_end(64 * 1024).await?;
    let resp: DirectoryResponse = serde_json::from_slice(trim_trailing_newline(&data))?;
    Ok(resp)
}

fn trim_trailing_newline(buf: &[u8]) -> &[u8] {
    match buf.last() {
        Some(&b'\n') => &buf[..buf.len() - 1],
        _ => buf,
    }
}

fn short_fp(key: &[u8; 32]) -> String {
    bs58::encode(&key[..8]).into_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn registry() -> Arc<DirectoryRegistry> {
        DirectoryRegistry::new()
    }

    #[test]
    fn register_then_lookup_returns_the_advertised_port_paired_with_observed_ip() {
        let r = registry();
        let key = [9u8; 32];
        // Observed remote address has ephemeral port 55555.
        let observed = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 55555);
        let req = DirectoryRequest {
            kind: KIND_DIRECTORY.to_string(),
            op: DirectoryOp::Register,
            public_key: key,
            ttl_seconds: Some(60),
            listen_port: Some(9990),
        };
        let resp = handle_register(&req, observed, key, &r);
        assert!(matches!(
            resp,
            DirectoryResponse::Registered {
                effective_ttl_seconds: 60
            }
        ));
        let found = r.lookup(&key).unwrap();
        // IP comes from the observed address, port from the advertised one.
        assert_eq!(found.ip(), observed.ip());
        assert_eq!(found.port(), 9990);
    }

    #[test]
    fn register_without_listen_port_falls_back_to_observed_port() {
        let r = registry();
        let key = [1u8; 32];
        let observed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345);
        let req = DirectoryRequest {
            kind: KIND_DIRECTORY.to_string(),
            op: DirectoryOp::Register,
            public_key: key,
            ttl_seconds: None,
            listen_port: None,
        };
        let _ = handle_register(&req, observed, key, &r);
        let found = r.lookup(&key).unwrap();
        assert_eq!(found, observed);
    }

    #[test]
    fn ttl_is_clamped_to_max() {
        let r = registry();
        let key = [2u8; 32];
        let req = DirectoryRequest {
            kind: KIND_DIRECTORY.to_string(),
            op: DirectoryOp::Register,
            public_key: key,
            ttl_seconds: Some(MAX_TTL_SECONDS * 10),
            listen_port: None,
        };
        let observed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9990);
        let resp = handle_register(&req, observed, key, &r);
        match resp {
            DirectoryResponse::Registered {
                effective_ttl_seconds,
            } => {
                assert_eq!(effective_ttl_seconds, MAX_TTL_SECONDS);
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[test]
    fn ttl_of_zero_or_unset_uses_default() {
        let r = registry();
        let key = [3u8; 32];
        let observed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9990);
        for ttl in [None, Some(0)] {
            let req = DirectoryRequest {
                kind: KIND_DIRECTORY.to_string(),
                op: DirectoryOp::Register,
                public_key: key,
                ttl_seconds: ttl,
                listen_port: None,
            };
            let resp = handle_register(&req, observed, key, &r);
            match resp {
                DirectoryResponse::Registered {
                    effective_ttl_seconds,
                } => {
                    assert_eq!(effective_ttl_seconds, DEFAULT_TTL_SECONDS);
                }
                other => panic!("unexpected response: {other:?}"),
            }
        }
    }

    #[test]
    fn register_rejects_key_other_than_requester_identity() {
        let r = registry();
        let requester = [1u8; 32];
        let victim = [2u8; 32];
        let observed = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9990);
        let req = DirectoryRequest {
            kind: KIND_DIRECTORY.to_string(),
            op: DirectoryOp::Register,
            public_key: victim,
            ttl_seconds: Some(60),
            listen_port: Some(9990),
        };
        // Registrant authenticated as `requester` tries to register `victim`.
        let resp = handle_register(&req, observed, requester, &r);
        assert!(matches!(resp, DirectoryResponse::Error { .. }));
        // Neither key ends up in the registry.
        assert!(r.lookup(&victim).is_none());
        assert!(r.lookup(&requester).is_none());
    }

    #[test]
    fn register_is_bound_to_requester_identity_not_body_key() {
        let r = registry();
        let requester = [3u8; 32];
        let observed = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)), 4444);
        let req = DirectoryRequest {
            kind: KIND_DIRECTORY.to_string(),
            op: DirectoryOp::Register,
            public_key: requester,
            ttl_seconds: Some(60),
            listen_port: Some(9990),
        };
        let resp = handle_register(&req, observed, requester, &r);
        assert!(matches!(resp, DirectoryResponse::Registered { .. }));
        assert!(r.lookup(&requester).is_some());
    }

    #[test]
    fn register_rejects_new_keys_once_registry_is_full() {
        let r = registry();
        let addr: SocketAddr = "127.0.0.1:9990".parse().unwrap();
        // Fill to capacity with live entries.
        for i in 0..MAX_REGISTRY_ENTRIES {
            let mut key = [0u8; 32];
            key[0] = (i & 0xff) as u8;
            key[1] = (i >> 8) as u8;
            assert!(r.register(key, addr, Duration::from_secs(600)));
        }
        assert_eq!(r.size(), MAX_REGISTRY_ENTRIES);
        // A brand-new key is refused.
        assert!(!r.register([0xffu8; 32], addr, Duration::from_secs(600)));
        // Refreshing an existing key still works.
        let mut existing = [0u8; 32];
        existing[0] = 1;
        assert!(r.register(existing, addr, Duration::from_secs(600)));
    }

    #[test]
    fn lookup_of_unknown_key_returns_miss() {
        let r = registry();
        let req = DirectoryRequest {
            kind: KIND_DIRECTORY.to_string(),
            op: DirectoryOp::Lookup,
            public_key: [42u8; 32],
            ttl_seconds: None,
            listen_port: None,
        };
        assert!(matches!(handle_lookup(&req, &r), DirectoryResponse::Miss));
    }

    #[test]
    fn expired_entry_is_pruned_on_lookup() {
        let r = registry();
        let key = [5u8; 32];
        // Insert with a TTL of zero by going through the raw map.
        r.entries.write().insert(
            key,
            DirectoryEntry {
                addr: "127.0.0.1:9990".parse().unwrap(),
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
        assert!(r.lookup(&key).is_none());
        assert_eq!(r.size(), 0, "expired entry should be removed on lookup");
    }

    #[test]
    fn prune_drops_only_expired_entries() {
        let r = registry();
        r.register(
            [1u8; 32],
            "127.0.0.1:1".parse().unwrap(),
            Duration::from_secs(60),
        );
        r.entries.write().insert(
            [2u8; 32],
            DirectoryEntry {
                addr: "127.0.0.1:2".parse().unwrap(),
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
        let dropped = r.prune();
        assert_eq!(dropped, 1);
        assert!(r.lookup(&[1u8; 32]).is_some());
        assert!(r.lookup(&[2u8; 32]).is_none());
    }

    #[test]
    fn request_roundtrip_serde() {
        let req = DirectoryRequest {
            kind: KIND_DIRECTORY.to_string(),
            op: DirectoryOp::Register,
            public_key: [7u8; 32],
            ttl_seconds: Some(120),
            listen_port: Some(9990),
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: DirectoryRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, req);
    }

    #[test]
    fn response_roundtrip_serde() {
        for r in [
            DirectoryResponse::Registered {
                effective_ttl_seconds: 300,
            },
            DirectoryResponse::Hit {
                addr: "127.0.0.1:9990".to_string(),
            },
            DirectoryResponse::Miss,
            DirectoryResponse::Error {
                reason: "denied".to_string(),
            },
        ] {
            let json = serde_json::to_string(&r).unwrap();
            let decoded: DirectoryResponse = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, r);
        }
    }

    #[test]
    fn trim_trailing_newline_only_strips_one_byte() {
        assert_eq!(trim_trailing_newline(b"abc\n"), b"abc");
        assert_eq!(trim_trailing_newline(b"abc"), b"abc");
        assert_eq!(trim_trailing_newline(b""), b"");
    }
}

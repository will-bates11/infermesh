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

use crate::relay::KIND_DIRECTORY;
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
    /// The directory rejected the request. `reason` is human-readable.
    Error { reason: String },
}

/// Default and ceiling TTLs in seconds. A client asking for a longer TTL
/// is clamped; one asking for zero (or omitting it) gets the default.
const DEFAULT_TTL_SECONDS: u32 = 300;
const MAX_TTL_SECONDS: u32 = 3600;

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

    pub fn register(&self, public_key: [u8; 32], addr: SocketAddr, ttl: Duration) {
        self.entries.write().insert(
            public_key,
            DirectoryEntry {
                addr,
                expires_at: Instant::now() + ttl,
            },
        );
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

/// Handle one inbound directory stream from a connected peer. `remote_addr`
/// is what the QUIC endpoint observed as the peer's source address; the
/// directory uses (remote_addr.ip, request.listen_port_or_remote_port) as
/// the registered address.
pub async fn handle_directory_stream(
    send: SendStream,
    data: &[u8],
    remote_addr: SocketAddr,
    registry: &DirectoryRegistry,
) -> Result<(), DirectoryError> {
    let pos = data.iter().position(|&b| b == b'\n').unwrap_or(data.len());
    let request: DirectoryRequest = serde_json::from_slice(&data[..pos])?;
    let response = match request.op {
        DirectoryOp::Register => handle_register(&request, remote_addr, registry),
        DirectoryOp::Lookup => handle_lookup(&request, registry),
    };
    write_response(send, &response).await
}

fn handle_register(
    req: &DirectoryRequest,
    remote_addr: SocketAddr,
    registry: &DirectoryRegistry,
) -> DirectoryResponse {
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
    registry.register(
        req.public_key,
        addr,
        Duration::from_secs(ttl_seconds as u64),
    );
    tracing::debug!(
        fingerprint = %short_fp(&req.public_key),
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
        let resp = handle_register(&req, observed, &r);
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
        let _ = handle_register(&req, observed, &r);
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
        let resp = handle_register(&req, observed, &r);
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
            let resp = handle_register(&req, observed, &r);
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

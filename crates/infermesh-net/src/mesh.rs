use crate::metrics::{MetricsSnapshot, PeerMetrics, ScoreWeights};
use crate::peer;
use crate::peers_file::{PeersFile, SavedPeer};
use crate::relay;
use crate::transport;
use infermesh_core::capability::{
    CapabilityMessage, ModelCapability, NeighborNode, PeerResources, ReachableModel,
};
use infermesh_core::translate::models_match;
use infermesh_crypto::certs::NodeCert;
use infermesh_crypto::identity::NodeIdentity;
use infermesh_crypto::invite::InviteData;
use parking_lot::RwLock as PlRwLock;
use quinn::{Connection, Endpoint};
use rand::seq::SliceRandom;
use rustls::pki_types::CertificateDer;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinSet;

/// Alias for the inner peer table stored behind the Arc snapshot lock.
type PeerTable = Arc<HashMap<[u8; 32], ConnectedPeer>>;

/// A connected peer with its QUIC connection and capabilities.
#[derive(Clone)]
pub struct ConnectedPeer {
    pub connection: Connection,
    /// What the peer last advertised. Shared, not owned: routing clones a
    /// `ConnectedPeer` for every candidate on every request, and an owned
    /// message meant deep-copying that peer's whole model catalogue each
    /// time, several allocations per model, whichever one model the request
    /// was for. The cost grew with the size of every candidate's library and
    /// was invisible on a test mesh of small ones. A refresh replaces the
    /// `Arc`; nothing mutates a message in place.
    pub capabilities: Arc<CapabilityMessage>,
    pub public_key: [u8; 32],
    pub addr: SocketAddr,
    pub metrics: Arc<PeerMetrics>,
}

/// One connected peer as the status endpoints present it.
///
/// A struct rather than the tuple this used to be: it had reached six fields
/// positionally, and residency adds two more that mean nothing without names.
pub struct PeerStatus {
    pub node_name: String,
    pub addr: SocketAddr,
    pub models: Vec<String>,
    pub metrics: MetricsSnapshot,
    /// The peer's measured score. Model-independent, so it carries no residency
    /// penalty: whether a peer is warm is a fact about a particular model, not
    /// about the peer.
    pub routing_score: u64,
    pub fingerprint: String,
    /// Whether the peer reports an accelerator. `None` when it cannot say,
    /// which includes a peer with nothing currently loaded.
    pub accelerator: Option<bool>,
    /// Models the peer currently holds in memory. Empty when it reports no
    /// residency at all, which is not the same as reporting nothing loaded;
    /// `accelerator` being `None` alongside an empty list is the tell.
    pub loaded_models: Vec<String>,
    /// Whether the connection to the peer is still open. A peer that died
    /// stays in the table, with a closed connection, until the health
    /// monitor sweeps it and tries to reconnect.
    pub connected: bool,
    /// Whether the peer says it is taking requests. False while it shuts
    /// down, and when its trust policy allows this node nothing.
    pub accepting_requests: bool,
    /// Nodes the peer says it is connected to, other than this node and
    /// nodes this node is connected to itself. The peer's own claim: nothing
    /// here has been verified, and a name is whatever that node calls itself.
    pub neighbors: Vec<NeighborStatus>,
}

/// A node one hop past a connected peer, as that peer reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeighborStatus {
    pub node_name: String,
    /// Same short handle a connected peer is shown with.
    pub fingerprint: String,
    /// 64 hex characters, the form a trust grant takes.
    pub public_key: String,
}

/// Whether a peer's models count as available through it.
///
/// A peer that advertises `accepting_requests = false` is shutting down, or
/// has nothing it will let us use. Routing already skips such a peer. Every
/// listing and the reachable set we advertise onward have to skip it too, or
/// they describe models that a request for them will not be routed to:
/// `/v1/models` and `/v1/status` kept showing a draining peer's models, and
/// a node two hops out kept being told it could reach them.
///
/// The same goes for a peer whose connection has already closed. The health
/// monitor removes such a peer on its next sweep and tries to reconnect, but
/// that sweep is periodic, and until it ran the peer's models stayed listed
/// and stayed first in line for routing, each request failing against a
/// connection already known to be dead.
fn offers_models(peer: &ConnectedPeer) -> bool {
    peer.capabilities.accepting_requests && peer.connection.close_reason().is_none()
}

/// Where a pull addressed to a node should be sent. See
/// [`Mesh::resolve_pull_target`].
pub struct PullRoute {
    /// The connected peer to open the relay on: the target itself, or the
    /// peer that lists the target as a neighbor.
    pub via: ConnectedPeer,
    pub target: [u8; 32],
    pub target_name: String,
    /// Whether `via` is the target.
    pub direct: bool,
}

/// Why a pull target could not be resolved. Each carries display lines of the
/// form `name (fingerprint)` or `name (fingerprint) via peer`.
#[derive(Debug)]
pub enum PullTargetError {
    /// Nothing matched. Carries every node a pull could be addressed to.
    NotFound(Vec<String>),
    /// More than one node matched. Carries the candidates.
    Ambiguous(Vec<String>),
}

/// Whether `wanted`, as typed by an operator, refers to the node with this
/// key and name: its name, its short fingerprint, or its full key in hex.
fn node_matches(wanted: &str, key: &[u8; 32], name: &str) -> bool {
    wanted == name
        || wanted == bs58::encode(&key[..8]).into_string()
        || wanted.eq_ignore_ascii_case(&infermesh_core::trust::hex_encode_32(key))
}

fn describe_node(name: &str, key: &[u8; 32], via: Option<&str>) -> String {
    let fingerprint = bs58::encode(&key[..8]).into_string();
    match via {
        Some(via) => format!("{name} ({fingerprint}) via {via}"),
        None => format!("{name} ({fingerprint})"),
    }
}

/// Counts one relay request as in flight for as long as it is held.
struct InFlight(Arc<std::sync::atomic::AtomicUsize>);

impl InFlight {
    fn enter(counter: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Routing score for each peer, with peers that have never completed a request
/// ranked at the median of those that have rather than at zero. See
/// [`crate::metrics::effective_scores`].
fn effective_scores(peers: &[ConnectedPeer], w: &ScoreWeights) -> Vec<u64> {
    let metrics: Vec<Arc<PeerMetrics>> = peers.iter().map(|p| Arc::clone(&p.metrics)).collect();
    crate::metrics::effective_scores(&metrics, w)
}

/// Order candidates best-first by effective score plus what we know about each
/// peer's residency. The sort is stable, so the caller's shuffle still decides
/// the order among equal scores.
fn rank_by_score(peers: Vec<ConnectedPeer>, w: &ScoreWeights, model: &str) -> Vec<ConnectedPeer> {
    let scores = effective_scores(&peers, w);
    let mut paired: Vec<(u64, ConnectedPeer)> = scores
        .into_iter()
        .zip(peers)
        .map(|(score, peer)| {
            let penalty =
                crate::metrics::residency_penalty(peer.capabilities.resources.as_ref(), model, w);
            (score.saturating_add(penalty), peer)
        })
        .collect();
    paired.sort_by_key(|(score, _)| *score);
    paired.into_iter().map(|(_, peer)| peer).collect()
}

/// The mesh manager tracks peers and routes requests.
///
/// Mesh is intentionally NOT Clone: the singleton-per-process semantics are
/// communicated by always passing an `Arc<Mesh>`. Internally cheap-to-clone
/// fields (Endpoint, the various Arcs) are still cloned where needed.
pub struct Mesh {
    identity: Arc<NodeIdentity>,
    /// Cached self-signed cert built from the local identity. The DER bytes
    /// are reused across every outbound connection so we never re-run the
    /// rcgen pipeline on the request path.
    node_cert: Arc<NodeCert>,
    endpoint: Endpoint,
    /// Peers stored as an Arc snapshot so reads are a single atomic clone.
    /// Writers clone the inner HashMap, mutate it, then replace the Arc.
    peers: Arc<RwLock<PeerTable>>,
    our_capabilities: Arc<RwLock<CapabilityMessage>>,
    /// Inference backend used to serve relay requests forwarded to us
    /// from other peers. Boxed as a trait object so the relay side
    /// behaves the same regardless of whether the local backend is
    /// Ollama, vLLM, llama.cpp, MLX, or anything else OpenAI-compatible.
    backend: Arc<dyn infermesh_core::backend::Backend>,
    data_dir: Option<PathBuf>,
    trusted_keys: transport::TrustedKeys,
    /// Serializes mutations of the saved peers file so concurrent writers do
    /// not clobber each other's updates.
    peers_file_lock: Arc<Mutex<()>>,
    /// Routing-score weights consulted by the peer scorer.
    score_weights: ScoreWeights,
    /// Coalesces hot-path writes of peers.json into one write per debounce window.
    saver: Arc<PeersFileSaver>,
    /// When Some, this node accepts directory REGISTER/LOOKUP traffic and
    /// answers from this registry. When None, directory streams are
    /// refused with a log line.
    directory_registry: Option<Arc<crate::directory::DirectoryRegistry>>,
    /// How many forward hops a relay request may take beyond the first.
    /// Bounds both the advertised reachable set and the forward budget, so a
    /// wide mesh cannot turn into unbounded advertisement or an endless chain
    /// of forwards.
    max_relay_hops: u8,
    /// Liveness settings reused when dialing out, so outbound connections
    /// match the listener's.
    transport_timeouts: transport::TransportTimeouts,
    /// The advertisement we last pushed to each peer.
    ///
    /// Per peer, because no two peers are necessarily told the same thing:
    /// routes learned from a peer are left out of what it is sent, and so is
    /// anything the trust policy does not let it use. What a peer should hear
    /// therefore changes for reasons a single shared advertisement cannot
    /// see: a grant edited, a grant expiring, another peer joining.
    last_advertised: Mutex<HashMap<[u8; 32], CapabilityMessage>>,
    /// Set once the daemon has been told to stop. New relay requests are
    /// refused from then on; the ones in flight are left to finish.
    draining: AtomicBool,
    /// Relay requests this node is serving for peers right now. Shutdown
    /// waits for it to reach zero.
    relays_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    /// Authorization policy applied to incoming relay requests. Defaults
    /// to allow-all so upgrading nodes do not silently lock out their
    /// existing LAN peers; operators harden by editing `trust.toml`,
    /// running `infermesh trust add ... --default-deny`, or editing it live
    /// through the admin API. Wrapped in a lock so a runtime edit takes
    /// effect on the next relay without a restart; each inbound stream
    /// snapshots the current `Arc` under the lock.
    trust_policy: PlRwLock<Arc<infermesh_core::trust::TrustPolicy>>,
    /// Per-peer rate-limiter shared across all inbound relay streams.
    /// Lives on the Mesh so concurrent requests from one peer compete
    /// for the same token bucket.
    rate_limiter: Arc<infermesh_core::trust::RateLimiter>,
    /// Per-peer rate-limiter for inbound directory operations. Kept
    /// separate from the relay limiter because the two paths use
    /// different per-call caps (relay caps come from the trust policy;
    /// directory uses a fixed budget) and a token bucket's size must be
    /// stable per key. In-memory only; directory abuse is a live-traffic
    /// concern, so there is no restart-survival requirement here.
    directory_rate_limiter: Arc<infermesh_core::trust::RateLimiter>,
    /// Per-originator budget for model pulls served by this node. In memory
    /// only: a restart handing back a few pulls is not worth persisting.
    pull_rate_limiter: Arc<infermesh_core::trust::RateLimiter>,
    /// Peer keys this node has registered with as a rendezvous. Only a
    /// `PunchHint` pushed over a connection from one of these peers is
    /// honored; a hint from any other connected peer is dropped. This
    /// closes the `--no-tofu` allowlist bypass where any admitted peer
    /// could otherwise force us to trust an arbitrary key and dial an
    /// arbitrary address.
    rendezvous_keys: Arc<PlRwLock<HashSet<[u8; 32]>>>,
    /// Short-lived admission grants for hole-punch requesters, shared with
    /// the TLS client-cert verifier. A brokered punch records its expected
    /// requester here (with an expiry) instead of in `trusted_keys`, so a
    /// failed or unused punch leaves no permanent trust grant.
    pending_punch_keys: transport::PendingPunchKeys,
    /// Ring buffer of recent mesh routing decisions, for the status endpoint
    /// and dashboard. Purely observational; never consulted for routing.
    routing_log: Arc<crate::routing_log::RoutingLog>,
}

/// How often the directory registry is pruned of expired entries when a
/// node runs in directory mode. Lazy expiry on lookup already reclaims
/// keys that are queried; this task reclaims keys that registered and
/// were never looked up so memory stays bounded.
const DIRECTORY_PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// How often the trusted-key set is reconciled against the authoritative
/// sources (saved peers + active connections). Long enough not to churn,
/// short enough that a `peers remove` or `--no-tofu` change takes effect
/// without a daemon restart.
const TRUSTED_KEYS_RECONCILE_INTERVAL: Duration = Duration::from_secs(60);

/// Spawn the background task that periodically prunes expired entries
/// from a directory registry. Holds its own Arc clone so it runs for the
/// lifetime of the process once directory mode is enabled.
fn spawn_directory_pruner(registry: Arc<crate::directory::DirectoryRegistry>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(DIRECTORY_PRUNE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let dropped = registry.prune();
            if dropped > 0 {
                tracing::debug!(dropped, "directory: pruned expired registry entries");
            }
        }
    });
}

/// Maximum delay between a save request and the actual peers.json write.
/// Long enough to absorb the burst of new connections that follows a daemon
/// start, short enough that an operator-visible state change persists quickly.
const SAVE_PEERS_DEBOUNCE: Duration = Duration::from_millis(500);

/// How often the periodic flusher checks whether the rate limiter
/// has dirty buckets to snapshot. Tight enough that a kill+restart
/// won't reset more than a few seconds of consumed tokens; loose
/// enough that idle peers don't churn the disk.
const RATE_LIMITER_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

/// How often a running node re-reads `trust.toml` to pick up edits made
/// outside the daemon. Short, because the window between revoking a peer and
/// that revocation taking effect is exactly the window in which the operator
/// believes they are protected and are not. The check is a `stat`, so a tight
/// interval costs almost nothing; the file is only parsed when it changes.
pub const TRUST_POLICY_RELOAD_INTERVAL: Duration = Duration::from_secs(3);

/// Spawn the background task that snapshots the rate limiter to disk
/// when its dirty flag is set. No-op for in-memory limiters (those have
/// no path), but the task still spins so the limiter Arc is owned by
/// exactly one place.
fn spawn_rate_limiter_flusher(rate_limiter: Arc<infermesh_core::trust::RateLimiter>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(RATE_LIMITER_FLUSH_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // First tick fires immediately; skip it so we don't write a
        // fresh-but-empty snapshot on startup.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if rate_limiter.take_dirty()
                && let Err(e) = rate_limiter.save()
            {
                tracing::warn!(error = %e, "failed to persist rate limiter snapshot");
            }
        }
    });
}

/// How long a rendezvous-brokered punch grant admits the expected
/// requester. Long enough for the simultaneous-open QUIC handshake to
/// complete on slow links, short enough that a stale grant does not linger.
const PUNCH_ADMIT_WINDOW: Duration = Duration::from_secs(30);

/// Extract a connected peer's Ed25519 public key from its QUIC mTLS cert.
/// Returns `None` when no peer identity is present or the cert cannot be
/// parsed; callers treat that as "cannot authenticate this connection".
fn connection_peer_key(conn: &Connection) -> Option<[u8; 32]> {
    conn.peer_identity()
        .and_then(|certs: Box<dyn std::any::Any>| {
            let certs = certs.downcast::<Vec<CertificateDer<'static>>>().ok()?;
            certs.first().and_then(NodeCert::extract_public_key)
        })
}

/// Default forward budget. Two hops is what a hub-and-spoke mesh needs for
/// one spoke to reach another through the hub, and stopping there keeps the
/// blast radius of a misbehaving forwarder small.
pub const DEFAULT_MAX_RELAY_HOPS: u8 = 2;

/// Whether an address is one a remote rendezvous must never steer us
/// toward dialing: loopback, unspecified, or link-local. Private LAN
/// ranges are intentionally allowed because same-LAN meshes are a primary
/// use case; the guard only fires when the brokering rendezvous is itself
/// remote (a local rendezvous legitimately reports loopback in tests and
/// single-host setups).
fn is_punch_target_forbidden_from_remote(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            // fe80::/10 is the IPv6 link-local block.
            v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum StreamKind {
    Relay,
    Capability,
    Directory,
    PunchHint,
}

/// Classify the first JSON line of an incoming stream. Returns:
///   - Some(Relay) if the explicit kind is "relay" or, lacking a kind, the
///     legacy structural test (method + stream fields) succeeds.
///   - Some(Capability) for explicit "capability" kind, the absence of a
///     kind discriminator together with no relay-shaped fields, or any other
///     legacy capability shape.
///   - Some(Directory) for the directory service (REGISTER / LOOKUP / RequestConnect).
///   - Some(PunchHint) for the rendezvous-initiated hole-punching push.
///   - None when the data does not contain a complete JSON line or contains
///     a kind value we do not understand. Unknown kinds are rejected
///     explicitly rather than silently coerced so a future protocol can
///     change behavior safely.
fn classify_incoming_stream(data: &[u8]) -> Option<StreamKind> {
    let pos = data.iter().position(|&b| b == b'\n')?;
    let value: serde_json::Value = serde_json::from_slice(&data[..pos]).ok()?;
    match value.get("kind").and_then(|k| k.as_str()) {
        Some(relay::KIND_RELAY) => Some(StreamKind::Relay),
        Some(relay::KIND_CAPABILITY) => Some(StreamKind::Capability),
        Some(relay::KIND_DIRECTORY) => Some(StreamKind::Directory),
        Some(relay::KIND_PUNCH_HINT) => Some(StreamKind::PunchHint),
        Some(other) => {
            tracing::warn!(
                unknown_kind = other,
                "rejecting incoming stream with unknown kind"
            );
            None
        }
        None => {
            // Legacy peer without an explicit discriminator. Fall back to the
            // historical "RelayHeader requires method + stream" structural
            // detection.
            if value.get("method").is_some() && value.get("stream").is_some() {
                Some(StreamKind::Relay)
            } else {
                Some(StreamKind::Capability)
            }
        }
    }
}

/// Maximum size of a non-relay control stream (capability / directory /
/// punch_hint). These carry a single short JSON line, so cap them well below
/// the 32 MiB relay budget, a peer must not be able to force large buffers
/// using the cheap stream kinds. Matches the capability handler's own limit.
const NON_RELAY_MAX_BYTES: usize = 64 * 1024;

/// Why an inbound stream could not be turned into `(kind, payload)`.
#[derive(Debug)]
enum StreamReadError {
    /// The QUIC recv side errored.
    Read(quinn::ReadError),
    /// The payload exceeded the cap for its (provisional) kind before it
    /// finished. Before classification the cap is `NON_RELAY_MAX_BYTES`, so a
    /// peer cannot force a large buffer with a control stream or by withholding
    /// the classifying newline.
    TooLarge,
    /// EOF was reached without a classifiable first JSON line.
    Unclassifiable,
}

impl std::fmt::Display for StreamReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamReadError::Read(e) => write!(f, "read error: {e}"),
            StreamReadError::TooLarge => {
                write!(f, "stream exceeded its size cap before classification")
            }
            StreamReadError::Unclassifiable => write!(f, "stream had no classifiable first line"),
        }
    }
}

/// Read an inbound bidi stream just far enough to classify it, then read the
/// rest under a kind-appropriate cap: the full `MAX_RELAY_BYTES` for relay
/// requests, but only `NON_RELAY_MAX_BYTES` for the tiny control streams
/// (capability / directory / punch_hint). This stops a connected peer from
/// forcing 32 MiB buffers with a cheap stream kind, which the old
/// read-everything-then-classify path allowed.
async fn read_classified_stream(
    recv: &mut quinn::RecvStream,
) -> Result<(StreamKind, Vec<u8>), StreamReadError> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8 * 1024];
    let mut kind: Option<StreamKind> = None;
    // Until the kind is known, bound the read to the small control-stream cap.
    // A relay header is a tiny first line, so a real relay is classified long
    // before this matters and its cap is then raised to MAX_RELAY_BYTES.
    let mut max = NON_RELAY_MAX_BYTES;

    while let Some(n) = recv.read(&mut tmp).await.map_err(StreamReadError::Read)? {
        buf.extend_from_slice(&tmp[..n]);
        if kind.is_none()
            && let Some(k) = classify_incoming_stream(&buf)
        {
            max = match k {
                StreamKind::Relay => relay::MAX_RELAY_BYTES,
                _ => NON_RELAY_MAX_BYTES,
            };
            kind = Some(k);
        }
        if buf.len() > max {
            return Err(StreamReadError::TooLarge);
        }
    }

    match kind.or_else(|| classify_incoming_stream(&buf)) {
        Some(k) => Ok((k, buf)),
        None => Err(StreamReadError::Unclassifiable),
    }
}

/// Handle a `PunchHint` that a rendezvous pushed to us. Authenticates the
/// pusher, sanity-checks the brokered address, grants the requester a
/// short-lived admission window, and initiates an outbound `connect_with`
/// toward the requester. The outbound packet is what creates our local NAT
/// binding; the requester is simultaneously doing the same in the other
/// direction. Whichever direction's handshake completes first wins; the
/// loser times out harmlessly.
///
/// `pusher_key` is the mTLS-verified identity of the peer that pushed this
/// hint and `pusher_addr` is its observed remote address. A hint is only
/// honored when `pusher_key` is a peer we registered with as a rendezvous
/// (`Mesh::register_with_rendezvous`); otherwise any already-admitted peer
/// could force us to trust an arbitrary key and dial an arbitrary host.
async fn handle_punch_hint(
    mesh: Arc<Mesh>,
    data: &[u8],
    pusher_key: [u8; 32],
    pusher_addr: SocketAddr,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Only a peer we explicitly registered with as a rendezvous may broker
    // a punch. This is the authentication the previous unconditional
    // pre-trust lacked.
    if !mesh.rendezvous_keys.read().contains(&pusher_key) {
        tracing::warn!(
            pusher = %bs58::encode(&pusher_key[..8]).into_string(),
            "ignoring punch hint from a peer that is not a registered rendezvous",
        );
        return Ok(());
    }

    let pos = data.iter().position(|&b| b == b'\n').unwrap_or(data.len());
    let hint: crate::directory::PunchHint = serde_json::from_slice(&data[..pos])?;
    let requester_addr: SocketAddr =
        hint.requester_addr
            .parse()
            .map_err(|e: std::net::AddrParseError| {
                Box::<dyn std::error::Error + Send + Sync>::from(e.to_string())
            })?;

    // Refuse to be steered at loopback/link-local/unspecified addresses by a
    // remote rendezvous (an SSRF-style forced dial at internal services). A
    // local rendezvous legitimately brokers loopback targets, so the guard
    // only applies when the pusher itself is remote.
    if !pusher_addr.ip().is_loopback()
        && is_punch_target_forbidden_from_remote(&requester_addr.ip())
    {
        tracing::warn!(
            requester_addr = %requester_addr,
            pusher_addr = %pusher_addr,
            "ignoring punch hint: remote rendezvous brokered a non-routable target address",
        );
        return Ok(());
    }

    tracing::info!(
        requester_addr = %requester_addr,
        fingerprint = %bs58::encode(&hint.requester_public_key[..8]).into_string(),
        "received punch hint; opening outbound NAT binding"
    );

    // Grant the requester a short-lived admission window so the inbound TLS
    // handshake is accepted even under --no-tofu, WITHOUT polluting the
    // permanent trusted set. The grant expires on its own; we also remove
    // it explicitly when the window closes so a failed punch leaves nothing
    // behind. A successful handshake promotes the peer through the normal
    // connect path, which is what makes the trust durable.
    let expiry = Instant::now() + PUNCH_ADMIT_WINDOW;
    mesh.pending_punch_keys
        .write()
        .insert(hint.requester_public_key, expiry);

    let pending = Arc::clone(&mesh.pending_punch_keys);
    let requester_key = hint.requester_public_key;
    tokio::spawn(async move {
        tokio::time::sleep(PUNCH_ADMIT_WINDOW).await;
        pending.write().remove(&requester_key);
    });

    // Spawn an outbound connect_with toward the requester. The spawn
    // detaches because we don't care about the result on the caller
    // path; the resulting peer entry shows up in the peers map if the
    // handshake completes, just like any normal connect.
    let invite = InviteData {
        addr: requester_addr,
        public_key: hint.requester_public_key,
        expires_at: None,
        via_rendezvous: false,
    };
    tokio::spawn(async move {
        if let Err(e) = mesh.connect_to_peer_inner(&invite).await {
            tracing::debug!(
                error = %e,
                addr = %requester_addr,
                "punch-initiated connect_with did not complete; the inbound \
                 direction may still have succeeded",
            );
        } else {
            tracing::info!(
                addr = %requester_addr,
                "punch-initiated connection established",
            );
        }
    });
    Ok(())
}

/// Record every connected peer in `peers.json`, keeping the entries already
/// there.
///
/// The file is the list of peers to dial again, so a peer stays in it while
/// it is offline: that is exactly when the entry is needed. Writing only the
/// connected set would forget a peer for being down at the moment something
/// else caused a save, and under `--no-tofu` forgetting a peer also locks it
/// out. An entry leaves the file only when the operator removes the peer.
///
/// The read and the write happen under `lock` so two saves cannot interleave.
/// A file that cannot be read is left alone rather than replaced: overwriting
/// it would turn a transient read error into the loss of every saved peer.
async fn persist_connected_peers(path: &std::path::Path, connected: &PeerTable, lock: &Mutex<()>) {
    let _guard = lock.lock().await;
    let mut file = match PeersFile::load(path).await {
        Ok(file) => file,
        Err(e) => {
            tracing::error!(error = %e, "cannot read peers file; not saving peers");
            return;
        }
    };
    for peer in connected.values() {
        file.add_peer(SavedPeer {
            addr: peer.addr,
            public_key: peer.public_key,
            node_name: peer.capabilities.node_name.clone(),
        });
    }
    if let Err(e) = file.save(path).await {
        tracing::error!(error = %e, "failed to save peers");
    }
}

/// Owns the state needed to write peers.json. Lives inside an Arc so the
/// debounce task can be spawned without borrowing the parent Mesh.
struct PeersFileSaver {
    peers: Arc<RwLock<PeerTable>>,
    data_dir: Option<PathBuf>,
    file_lock: Arc<Mutex<()>>,
    pending: AtomicBool,
}

impl PeersFileSaver {
    async fn save_now(&self) {
        let Some(ref data_dir) = self.data_dir else {
            return;
        };
        let path = PeersFile::default_path(data_dir);
        let snapshot = Arc::clone(&*self.peers.read().await);
        persist_connected_peers(&path, &snapshot, &self.file_lock).await;
    }

    fn request_save(self: &Arc<Self>) {
        if self.data_dir.is_none() {
            return;
        }
        if self.pending.swap(true, Ordering::SeqCst) {
            // A write is already scheduled; it will read the latest peers
            // state when it fires, so this update is implicitly captured.
            return;
        }
        let saver = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(SAVE_PEERS_DEBOUNCE).await;
            saver.pending.store(false, Ordering::SeqCst);
            saver.save_now().await;
        });
    }
}

impl Mesh {
    /// Create a new mesh manager and start the QUIC endpoint.
    ///
    /// `accept_any` controls trust-on-first-use admission for inbound peers
    /// whose key is not yet in the trust set. Set to true for invite-issuing
    /// nodes; set to false for hardened deployments.
    /// `score_weights` controls the routing scorer; pass
    /// `ScoreWeights::default()` to keep the historical formula.
    /// `backend` is the local inference backend this node uses to serve
    /// any relay request another peer forwards to it. Construct via
    /// `infermesh_core::backend_ollama::OllamaBackend` or
    /// `infermesh_core::backend_openai::OpenAiBackend`.
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        identity: NodeIdentity,
        bind_addr: SocketAddr,
        node_name: String,
        backend: Arc<dyn infermesh_core::backend::Backend>,
        data_dir: Option<PathBuf>,
        accept_any: bool,
        score_weights: ScoreWeights,
        trust_policy: Option<Arc<infermesh_core::trust::TrustPolicy>>,
        transport_timeouts: transport::TransportTimeouts,
    ) -> Result<Self, transport::TransportError> {
        let trusted_keys: transport::TrustedKeys = Arc::new(PlRwLock::new(HashSet::new()));
        let pending_punch_keys: transport::PendingPunchKeys =
            Arc::new(PlRwLock::new(HashMap::new()));
        let accept_any_flag = Arc::new(AtomicBool::new(accept_any));
        let node_cert = Arc::new(
            NodeCert::generate(&identity)
                .map_err(|e| transport::TransportError::Cert(e.to_string()))?,
        );
        let server_config = transport::build_server_config(
            &node_cert,
            Arc::clone(&trusted_keys),
            Arc::clone(&pending_punch_keys),
            Arc::clone(&accept_any_flag),
            transport_timeouts,
        )?;
        let endpoint = transport::create_endpoint(bind_addr, server_config).await?;

        let listen_port = endpoint.local_addr().ok().map(|a| a.port());

        let capabilities = CapabilityMessage {
            kind: "capability".to_string(),
            node_name,
            models: Vec::new(),
            accepting_requests: true,
            version: infermesh_core::capability::PROTOCOL_VERSION,
            listen_port,
            // Filled in per send by `outbound_capabilities`, since what we can
            // reach depends on who is connected at that moment.
            reachable: Vec::new(),
            // Populated by the capability refresh once the backend has been
            // asked what it holds. None until then, which peers read as no
            // information rather than as an empty backend.
            resources: None,
            neighbors: Vec::new(),
        };

        let peers: Arc<RwLock<PeerTable>> = Arc::new(RwLock::new(Arc::new(HashMap::new())));
        let peers_file_lock: Arc<Mutex<()>> = Arc::new(Mutex::new(()));
        let saver = Arc::new(PeersFileSaver {
            peers: Arc::clone(&peers),
            data_dir: data_dir.clone(),
            file_lock: Arc::clone(&peers_file_lock),
            pending: AtomicBool::new(false),
        });

        let rate_limiter_path = data_dir
            .as_ref()
            .map(|d| infermesh_core::trust::RateLimiter::default_path(d));
        let rate_limiter = Arc::new(infermesh_core::trust::RateLimiter::load_or_new(
            rate_limiter_path,
        ));
        spawn_rate_limiter_flusher(Arc::clone(&rate_limiter));

        Ok(Self {
            identity: Arc::new(identity),
            node_cert,
            endpoint,
            peers,
            our_capabilities: Arc::new(RwLock::new(capabilities)),
            backend,
            data_dir,
            trusted_keys,
            peers_file_lock,
            score_weights,
            saver,
            directory_registry: None,
            max_relay_hops: DEFAULT_MAX_RELAY_HOPS,
            transport_timeouts,
            last_advertised: Mutex::new(HashMap::new()),
            draining: AtomicBool::new(false),
            relays_in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            trust_policy: PlRwLock::new(
                trust_policy
                    .unwrap_or_else(|| Arc::new(infermesh_core::trust::TrustPolicy::allow_all())),
            ),
            rate_limiter,
            directory_rate_limiter: Arc::new(infermesh_core::trust::RateLimiter::new()),
            pull_rate_limiter: Arc::new(infermesh_core::trust::RateLimiter::new()),
            rendezvous_keys: Arc::new(PlRwLock::new(HashSet::new())),
            pending_punch_keys,
            routing_log: Arc::new(crate::routing_log::RoutingLog::default()),
        })
    }

    /// Record a mesh routing decision (which peer served `model`, at what
    /// score, and whether it succeeded) for the status endpoint / dashboard.
    pub fn record_route(&self, model: &str, peer: &str, score: u64, ok: bool) {
        let unix_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.routing_log.record(model, peer, score, ok, unix_secs);
    }

    /// Requests this node has sent to a peer since it started, successful or
    /// not. Counts attempts, so a request that failed over to a second peer
    /// counts twice. Unaffected by peers disconnecting or reconnecting.
    pub fn total_routed(&self) -> u64 {
        self.routing_log.total()
    }

    /// The routing weights this node ranks peers with, so a caller recording
    /// a decision scores it the way the ranking did.
    pub fn score_weights(&self) -> &ScoreWeights {
        &self.score_weights
    }

    /// Recent mesh routing decisions, newest first.
    pub fn recent_routes(&self) -> Vec<crate::routing_log::RouteRecord> {
        self.routing_log.recent()
    }

    /// Turn this node into a directory server. After this returns, the
    /// node accepts REGISTER and LOOKUP traffic from connected peers and
    /// answers from the shared in-memory registry. The returned Arc is
    /// the same one the accept loop uses, so callers can inspect it for
    /// metrics, pruning, etc.
    pub fn enable_directory(&mut self) -> Arc<crate::directory::DirectoryRegistry> {
        let r = crate::directory::DirectoryRegistry::new();
        self.directory_registry = Some(Arc::clone(&r));
        // Reclaim expired entries on an interval so a directory node that
        // accumulates never-looked-up registrations stays bounded.
        spawn_directory_pruner(Arc::clone(&r));
        r
    }

    /// Register this node's identity with a peer acting as a rendezvous and
    /// remember that peer as a trusted rendezvous. Only after this call does
    /// the node honor `PunchHint`s pushed over that connection, so callers
    /// must register before expecting to be brokered.
    ///
    /// Requires an already-open connection to `rendezvous_key` (redeem a
    /// direct invite to the rendezvous first). Returns the TTL the directory
    /// granted so the caller can schedule its next refresh.
    pub async fn register_with_rendezvous(
        &self,
        rendezvous_key: [u8; 32],
        listen_port: Option<u16>,
        ttl_seconds: u32,
    ) -> Result<u32, Box<dyn std::error::Error + Send + Sync>> {
        let conn = {
            let snapshot = self.peers_snapshot().await;
            snapshot
                .get(&rendezvous_key)
                .map(|p| p.connection.clone())
                .ok_or_else(|| {
                    Box::<dyn std::error::Error + Send + Sync>::from(
                        "no open connection to the rendezvous; redeem a direct invite to it first",
                    )
                })?
        };
        let granted = crate::directory::send_register(
            &conn,
            self.identity.public_key_bytes(),
            listen_port,
            ttl_seconds,
        )
        .await?;
        // Trust this peer to broker punches to us only after a successful
        // registration round-trip.
        self.rendezvous_keys.write().insert(rendezvous_key);
        Ok(granted)
    }

    /// Closure the directory handler calls to resolve a registered peer's
    /// pubkey to its currently open QUIC connection, so the directory
    /// can push a `PunchHint` to it on `RequestConnect`. Looks up against
    /// the live peers map, not the directory registry's address-only view.
    fn directory_punch_pusher(&self) -> crate::directory::PunchPusher {
        let peers = Arc::clone(&self.peers);
        // `peers` is a `tokio::sync::RwLock<Arc<HashMap<...>>>`. The
        // pusher needs to be a *sync* closure that the directory's
        // request handler can call. We cannot await inside it, so we
        // use try_read; if the lock is contended at that instant we
        // just report "no open connection" and the punch is skipped.
        // Under realistic load this is fine: the peers map is updated
        // briefly on connect/disconnect, never held long.
        Arc::new(move |key: &[u8; 32]| -> Option<quinn::Connection> {
            let snapshot = peers.try_read().ok()?;
            snapshot.get(key).map(|p| p.connection.clone())
        })
    }

    /// Schedule a debounced peers-file write. Multiple calls within the
    /// debounce window coalesce into a single write. Use save_peers() when
    /// the write must be visible by the time the call returns (shutdown,
    /// reconnect_saved_peers).
    pub fn request_save(&self) {
        self.saver.request_save();
    }

    /// Update our capabilities (e.g., after querying Ollama for models).
    /// Returns true when the list actually changed, so a caller holding an
    /// `Arc` can decide whether a push to peers is warranted.
    pub async fn update_capabilities(&self, models: Vec<ModelCapability>) -> bool {
        let mut caps = self.our_capabilities.write().await;
        let changed = caps.models != models;
        caps.models = models;
        changed
    }

    /// Update what we advertise about our backend's resident models.
    ///
    /// Returns true when it changed, on the same contract as
    /// [`update_capabilities`](Self::update_capabilities). Residency moves on
    /// its own as models load on demand and expire, so this changes more often
    /// than the model list does, and each change costs one advertisement to
    /// each peer. That is bounded by the capability refresh interval rather
    /// than by request rate, so the traffic stays proportional to time, not to
    /// load.
    ///
    /// `None` means the backend could not tell us, and is stored as such: it
    /// must stay distinguishable from a backend that reported nothing loaded.
    pub async fn update_resources(&self, resources: Option<PeerResources>) -> bool {
        let mut caps = self.our_capabilities.write().await;
        let changed = caps.resources != resources;
        caps.resources = resources;
        changed
    }

    /// Replace the stored capabilities of an already-connected peer.
    ///
    /// Deliberately preserves the existing `ConnectedPeer` rather than
    /// rebuilding it: `metrics` is an `Arc<PeerMetrics>` carrying the peer's
    /// latency, failure, and score history, and inserting a fresh peer on
    /// every refresh would silently reset the scorer.
    ///
    /// Returns false if the peer is not connected.
    pub async fn update_peer_capabilities(
        &self,
        key: &[u8; 32],
        capabilities: CapabilityMessage,
    ) -> bool {
        let mut guard = self.peers.write().await;
        let Some(existing) = guard.get(key) else {
            return false;
        };
        let mut refreshed = existing.clone();
        refreshed.capabilities = Arc::new(capabilities);
        let mut map = (**guard).clone();
        map.insert(*key, refreshed);
        *guard = Arc::new(map);
        true
    }

    /// Our advertisement as it should go out right now: the stored
    /// capabilities plus a freshly computed reachable set.
    ///
    /// Computed per send rather than stored, because what we can reach is a
    /// function of who is currently connected and changes without our own
    /// model list changing at all.
    pub async fn outbound_capabilities(&self) -> CapabilityMessage {
        let mut caps = self.our_capabilities.read().await.clone();
        caps.reachable = self.compute_reachable(&caps, None).await;
        caps
    }

    /// What we advertise to one specific peer.
    ///
    /// Split horizon: routes we learned *from* `recipient` are left out of what
    /// we send *to* `recipient`. Telling a peer it can reach a model through us
    /// when our own route to that model goes back through that same peer
    /// describes a path that cannot work. The hop budget and the path check
    /// stop it from looping, so the cost is not a hang, but the consequences
    /// are real: the request burns a round trip to learn nothing, and the
    /// failure it produces names the wrong node. A node whose own backend is
    /// down asks a peer for its own model and is told "Peer 'other' could not
    /// serve this request: its backend failed", which is a confident and
    /// entirely wrong claim about a machine that is fine (#118).
    ///
    /// Excluding the recipient from the walk rather than filtering the result
    /// afterwards means the next-best route through some *other* peer is still
    /// advertised, instead of the model dropping out of the advertisement
    /// because its shortest route happened to be the one being suppressed.
    ///
    /// Matching is by public key, not node name: names are not unique, and
    /// suppressing the wrong peer's routes because two nodes share a name
    /// would silently shrink what the mesh can reach.
    ///
    /// The trust policy applies too. A peer is told only about models it is
    /// allowed to use, see [`Mesh::withhold_what_recipient_may_not_use`].
    pub async fn outbound_capabilities_for(&self, recipient: &[u8; 32]) -> CapabilityMessage {
        let mut caps = self.our_capabilities.read().await.clone();
        caps.reachable = self.compute_reachable(&caps, Some(recipient)).await;
        caps.neighbors = self.neighbors_for(recipient).await;
        self.withhold_what_recipient_may_not_use(&mut caps, recipient);
        caps
    }

    /// Stop taking new relay work and tell every peer so.
    ///
    /// Called when the daemon is asked to stop. Peers route by the
    /// advertisement, so pushing `accepting_requests = false` moves them to
    /// another node at once, without first having to see a request fail
    /// here. Requests already being served are untouched; the caller waits
    /// on [`Mesh::relays_in_flight`] for those.
    pub async fn begin_drain(self: &Arc<Self>) {
        self.draining.store(true, Ordering::SeqCst);
        self.our_capabilities.write().await.accepting_requests = false;
        self.broadcast_capabilities().await;
    }

    /// Whether [`Mesh::begin_drain`] has been called.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// How many relay requests this node is serving for peers right now.
    pub fn relays_in_flight(&self) -> usize {
        self.relays_in_flight.load(Ordering::SeqCst)
    }

    /// The nodes directly connected to this one, as told to `recipient`.
    ///
    /// Lets the recipient address a request to a machine one hop past us (a
    /// model pull), which model reachability cannot do: a node with no models
    /// is in nobody's reachable set. The recipient itself is left out, since
    /// it does not need to be told it is our peer.
    ///
    /// This discloses who we are connected to, so it follows the trust
    /// policy: a recipient the policy shuts out is told nothing. See
    /// [`Mesh::withhold_what_recipient_may_not_use`].
    async fn neighbors_for(&self, recipient: &[u8; 32]) -> Vec<NeighborNode> {
        let mut out: Vec<NeighborNode> = self
            .peers_snapshot()
            .await
            .iter()
            .filter(|(key, peer)| *key != recipient && peer.connection.close_reason().is_none())
            .map(|(key, peer)| NeighborNode {
                key: infermesh_core::trust::hex_encode_32(key),
                name: peer.capabilities.node_name.clone(),
            })
            .collect();
        // Deterministic, so an unchanged mesh is an unchanged advertisement.
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out.truncate(infermesh_core::capability::MAX_ADVERTISED_NEIGHBORS);
        out
    }

    /// What we advertise over a connection whose peer key is `key`.
    ///
    /// A connection with no verifiable key has no grant to look up, so it is
    /// shown what a peer without a grant may use: everything when the policy
    /// allows ungranted peers, and nothing when it does not. It must never
    /// fall back to the unfiltered advertisement, or failing to identify
    /// itself would be how a peer sees past the policy.
    async fn outbound_capabilities_for_connection(
        &self,
        key: Option<&[u8; 32]>,
    ) -> CapabilityMessage {
        match key {
            Some(k) => self.outbound_capabilities_for(k).await,
            None => {
                let mut caps = self.outbound_capabilities().await;
                if !self.trust_policy().default_allow {
                    caps.models.clear();
                    caps.reachable.clear();
                    caps.neighbors.clear();
                    caps.resources = None;
                    caps.accepting_requests = false;
                }
                caps
            }
        }
    }

    /// Remove from `caps` everything the trust policy would refuse `recipient`.
    ///
    /// The policy used to be enforced only when a request arrived. A peer
    /// with no grant, or a grant for a few models, was still sent the whole
    /// catalogue: every model's name, size, quantization and context length,
    /// which of them were loaded, and whether an accelerator was in use. It
    /// listed all of them as available, re-advertised them to its own
    /// neighbours as reachable, and routed requests here that could only be
    /// refused, each one recorded against this node as a failure.
    ///
    /// Request-time enforcement is unchanged and remains the control. This
    /// only stops the node describing what it will not serve.
    ///
    /// A peer left with nothing is also told the node is not accepting
    /// requests, so it stops considering it, and is sent no residency
    /// information at all: "nothing loaded" would still be a fact about this
    /// machine. Such a peer cannot tell a denial from a node with no models,
    /// which is intended.
    fn withhold_what_recipient_may_not_use(
        &self,
        caps: &mut CapabilityMessage,
        recipient: &[u8; 32],
    ) {
        use infermesh_core::trust::TrustDecision;
        let policy = self.trust_policy();
        let allowed =
            |model: &str| matches!(policy.evaluate(recipient, model), TrustDecision::Allow);

        // Who else is connected here is not something to tell a peer the
        // policy refuses outright.
        if !policy.admits(recipient) {
            caps.neighbors.clear();
        }

        let had_something = !caps.models.is_empty() || !caps.reachable.is_empty();
        caps.models.retain(|m| allowed(&m.name));
        caps.reachable.retain(|r| allowed(&r.name));
        if let Some(resources) = caps.resources.as_mut() {
            resources.loaded.retain(|l| allowed(&l.name));
        }
        if had_something && caps.models.is_empty() && caps.reachable.is_empty() {
            caps.accepting_requests = false;
            caps.resources = None;
        }
    }

    /// Models we cannot serve ourselves but can reach through a peer.
    ///
    /// A peer's own models are one hop away; anything that peer can reach is
    /// one further. Entries at or beyond `max_relay_hops` are dropped, so the
    /// advertisement stays bounded and cannot grow without limit as the mesh
    /// widens. Locally served models are excluded: advertising a detour to
    /// something we serve directly would only invite a pointless extra hop.
    async fn compute_reachable(
        &self,
        ours: &CapabilityMessage,
        exclude: Option<&[u8; 32]>,
    ) -> Vec<ReachableModel> {
        let local: HashSet<&str> = ours.models.iter().map(|m| m.name.as_str()).collect();
        // Keep the shortest known route per model name.
        let mut best: HashMap<String, ReachableModel> = HashMap::new();

        for (key, peer) in self.peers_snapshot().await.iter() {
            // Split horizon: never describe a route back to whoever we are
            // describing it to. See `outbound_capabilities_for`.
            if exclude == Some(key) {
                continue;
            }
            // Nor a route through a peer that has said it is not taking
            // requests. Routing will not send it anything, so advertising its
            // models onward would have a node further out ask us for one and
            // be told we could not serve it.
            if !offers_models(peer) {
                continue;
            }
            let via = peer.capabilities.node_name.clone();
            let direct = peer
                .capabilities
                .models
                .iter()
                .map(|m| (m.name.clone(), 1u8));
            let indirect = peer
                .capabilities
                .reachable
                .iter()
                .map(|r| (r.name.clone(), r.hops.saturating_add(1)));

            for (name, hops) in direct.chain(indirect) {
                if hops > self.max_relay_hops || local.contains(name.as_str()) {
                    continue;
                }
                let entry = best.entry(name.clone()).or_insert(ReachableModel {
                    name,
                    via: via.clone(),
                    hops,
                });
                if hops < entry.hops {
                    entry.hops = hops;
                    entry.via = via.clone();
                }
            }
        }

        let mut out: Vec<ReachableModel> = best.into_values().collect();
        // Deterministic order so an unchanged mesh produces an unchanged
        // advertisement, which the change detection in update_capabilities and
        // the refresh push both rely on.
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Re-advertise to peers if what we would advertise has changed.
    ///
    /// Covers both halves of staleness: our own model list changing, and our
    /// reachable set changing because a peer joined or left. Returns whether a
    /// push happened, which is mostly useful for logging.
    pub async fn broadcast_capabilities_if_changed(self: &Arc<Self>) -> bool {
        let snapshot = self.peers_snapshot().await;
        let mut due = Vec::new();
        for (key, peer) in snapshot.iter() {
            let caps = self.outbound_capabilities_for(key).await;
            due.push((*key, peer.clone(), caps));
        }
        {
            let mut last = self.last_advertised.lock().await;
            // Forget peers that have gone, so the map tracks the peer table
            // and a peer that returns is sent a fresh advertisement.
            last.retain(|key, _| snapshot.contains_key(key));
            due.retain(|(key, _, caps)| {
                let unchanged = last.get(key).is_some_and(|sent| {
                    sent.models == caps.models
                        && sent.reachable == caps.reachable
                        && sent.neighbors == caps.neighbors
                        && sent.resources == caps.resources
                        && sent.accepting_requests == caps.accepting_requests
                });
                if !unchanged {
                    last.insert(*key, caps.clone());
                }
                !unchanged
            });
        }
        let any = !due.is_empty();
        for (key, peer, caps) in due {
            self.push_capabilities(key, &peer, caps);
        }
        any
    }

    /// Re-exchange capabilities with every connected peer.
    ///
    /// The exchange is symmetric, so one round trip refreshes both directions:
    /// the peer learns our current models and we learn theirs. Each peer is
    /// handled on its own task so one slow or dead peer cannot stall the rest.
    pub async fn broadcast_capabilities(self: &Arc<Self>) {
        for (key, peer) in self.peers_snapshot().await.iter() {
            let caps = self.outbound_capabilities_for(key).await;
            self.last_advertised.lock().await.insert(*key, caps.clone());
            self.push_capabilities(*key, peer, caps);
        }
    }

    /// Send `caps` to one peer in the background and adopt what it sends back.
    fn push_capabilities(
        self: &Arc<Self>,
        key: [u8; 32],
        peer: &ConnectedPeer,
        caps: CapabilityMessage,
    ) {
        let conn = peer.connection.clone();
        let name = peer.capabilities.node_name.clone();
        let mesh = Arc::clone(self);
        tokio::spawn(async move {
            match peer::exchange_capabilities(&conn, &caps).await {
                Ok(peer_caps) => {
                    let models = peer_caps.models.len();
                    if mesh.update_peer_capabilities(&key, peer_caps).await {
                        tracing::debug!(peer = %name, models, "refreshed peer capabilities");
                    }
                }
                // A peer that is going away will fail here; the health
                // monitor owns eviction, so this only logs.
                Err(e) => {
                    tracing::debug!(peer = %name, error = %e, "capability refresh failed")
                }
            }
        });
    }

    /// Get the local endpoint's address.
    pub fn local_addr(&self) -> SocketAddr {
        self.endpoint
            .local_addr()
            .expect("QUIC endpoint must have a bound address")
    }

    /// Connect to a peer without persisting the peers file.
    /// Used internally when batch-reconnecting saved peers so the file is
    /// written only once after all reconnects complete.
    async fn connect_to_peer_inner(
        self: &Arc<Self>,
        invite: &InviteData,
    ) -> Result<(), transport::TransportError> {
        let client_config = transport::build_client_config(
            &self.node_cert,
            invite.public_key,
            self.transport_timeouts,
        )?;

        tracing::info!(addr = %invite.addr, "connecting to peer");
        let connection = self
            .endpoint
            .connect_with(client_config, invite.addr, "infermesh.local")?
            .await?;
        tracing::info!(addr = %invite.addr, "QUIC connection established");

        let our_caps = self.outbound_capabilities_for(&invite.public_key).await;
        let peer_caps = peer::exchange_capabilities(&connection, &our_caps)
            .await
            .map_err(|e| transport::TransportError::Tls(e.to_string()))?;

        tracing::info!(
            peer = %peer_caps.node_name,
            model_count = peer_caps.models.len(),
            "peer capabilities received"
        );

        let connected_peer = ConnectedPeer {
            connection: connection.clone(),
            capabilities: Arc::new(peer_caps),
            public_key: invite.public_key,
            addr: invite.addr,
            metrics: Arc::new(PeerMetrics::new()),
        };

        self.trusted_keys.write().insert(invite.public_key);

        let mut guard = self.peers.write().await;
        let mut map = (**guard).clone();
        map.insert(invite.public_key, connected_peer);
        *guard = Arc::new(map);

        // Spawn an acceptor on this outbound connection so the remote
        // side (typically a rendezvous) can push PunchHint streams to
        // us. Without this, only inbound connections would receive
        // pushed streams and the hole-punching mechanism would only
        // work in one direction.
        Arc::clone(self).spawn_outbound_stream_acceptor(connection);

        Ok(())
    }

    /// Serve one accepted bidirectional stream that carries a relay or control
    /// request (`Relay` / `Directory` / `PunchHint`). Shared by the inbound
    /// (`handle_incoming`) and outbound (`spawn_outbound_stream_acceptor`)
    /// acceptor loops so relay and directory traffic are served regardless of
    /// which side originally dialed the connection.
    ///
    /// `StreamKind::Capability` is intentionally NOT handled here: the two
    /// loops treat capability streams differently (inbound registers the peer;
    /// outbound ignores a redundant push), so callers must branch on it before
    /// calling this and never pass it in.
    async fn dispatch_control_or_relay(
        self: &Arc<Self>,
        connection: &Connection,
        send: quinn::SendStream,
        kind: StreamKind,
        data: &[u8],
    ) {
        let remote_addr = transport::canonical_addr(connection.remote_address());
        match kind {
            StreamKind::PunchHint => {
                let Some(pusher_key) = connection_peer_key(connection) else {
                    tracing::warn!(
                        remote_addr = %remote_addr,
                        "dropping punch hint: could not extract pusher identity",
                    );
                    return;
                };
                if let Err(e) =
                    handle_punch_hint(Arc::clone(self), data, pusher_key, remote_addr).await
                {
                    tracing::warn!(error = %e, "error handling punch hint");
                }
            }
            StreamKind::Directory => {
                let Some(registry) = self.directory_registry.as_ref() else {
                    tracing::warn!(
                        remote_addr = %remote_addr,
                        "received directory request but directory mode is disabled; \
                         start the daemon with --enable-directory to accept these",
                    );
                    return;
                };
                let pusher = self.directory_punch_pusher();
                let requester_key =
                    connection
                        .peer_identity()
                        .and_then(|certs: Box<dyn std::any::Any>| {
                            let certs = certs.downcast::<Vec<CertificateDer<'static>>>().ok()?;
                            certs.first().and_then(NodeCert::extract_public_key)
                        });
                if let Err(e) = crate::directory::handle_directory_stream(
                    send,
                    data,
                    remote_addr,
                    requester_key,
                    registry,
                    Some(&pusher),
                    &self.directory_rate_limiter,
                )
                .await
                {
                    tracing::error!(error = %e, "error handling directory request");
                }
            }
            StreamKind::Relay => {
                // Shutting down: take no new work. The advertisement already
                // went out saying so, but a peer may have picked us before it
                // arrived. Refusing here sends it to its next candidate now,
                // which beats starting a generation we would cut off.
                if self.is_draining() {
                    let mut send = send;
                    let _ = send.reset(quinn::VarInt::from_u32(relay::RESET_UPSTREAM));
                    return;
                }
                let _in_flight = InFlight::enter(&self.relays_in_flight);
                // Build the per-stream auth context from the peer's
                // mTLS-verified pubkey. Drop the stream if we cannot extract it
                // (would otherwise bypass the trust policy entirely).
                let peer_key =
                    connection
                        .peer_identity()
                        .and_then(|certs: Box<dyn std::any::Any>| {
                            let certs = certs.downcast::<Vec<CertificateDer<'static>>>().ok()?;
                            certs.first().and_then(NodeCert::extract_public_key)
                        });
                let Some(peer_key) = peer_key else {
                    tracing::warn!(
                        remote_addr = %remote_addr,
                        "dropping relay stream: could not extract peer public key",
                    );
                    return;
                };
                let auth = relay::PeerAuth {
                    peer: peer_key,
                    policy: Arc::clone(&self.trust_policy.read()),
                    rate_limiter: Arc::clone(&self.rate_limiter),
                    pull_rate_limiter: Arc::clone(&self.pull_rate_limiter),
                };
                // Give the relay a way to forward on: this node may be the hub
                // between two peers that cannot see each other.
                let forward = relay::ForwardContext {
                    self_key: self.identity.public_key_bytes(),
                    forwarder: self.as_ref(),
                };
                if let Err(e) = relay::handle_relay_request_data(
                    send,
                    data,
                    &self.backend,
                    Some(&auth),
                    Some(&forward),
                )
                .await
                {
                    tracing::error!(error = %e, "error handling relay request");
                }
            }
            StreamKind::Capability => {
                // Callers handle capability streams; never reached.
                drop(send);
            }
        }
    }

    /// Answer a capability push on an established connection and store the
    /// peer's refreshed list.
    ///
    /// Distinct from the connect-time path, which *registers* a new peer. Here
    /// the peer is already known, so only its capabilities are replaced and its
    /// metrics survive. A push from a connection whose identity cannot be read
    /// is answered but not stored, matching how the relay path treats an
    /// unverifiable peer.
    async fn handle_capability_refresh(
        self: &Arc<Self>,
        connection: &Connection,
        send: quinn::SendStream,
        data: &[u8],
    ) {
        // Resolve who is asking before answering, so the reply can leave out
        // the routes we learned from them. This is the path a refresh loop
        // runs on, so it is where a route reflected back at its source would
        // otherwise be re-established every cycle. An unverifiable peer is
        // still answered, with what a peer holding no grant may see, and
        // still not stored.
        let key = connection_peer_key(connection);
        let our_caps = self
            .outbound_capabilities_for_connection(key.as_ref())
            .await;
        let peer_caps = match peer::handle_capability_exchange_data(send, data, &our_caps).await {
            Ok(caps) => caps,
            Err(e) => {
                crate::prom::CAPABILITY_EXCHANGE_FAILURES.inc();
                tracing::debug!(error = %e, "capability refresh exchange failed");
                return;
            }
        };
        let Some(key) = key else {
            tracing::debug!("ignoring capability refresh from an unverifiable peer");
            return;
        };
        let name = peer_caps.node_name.clone();
        let models = peer_caps.models.len();
        if self.update_peer_capabilities(&key, peer_caps).await {
            tracing::debug!(peer = %name, models, "applied capability refresh from peer");
            // What this peer offers is part of what we can reach, so its
            // change may change what our other peers should hear. Pass it on
            // now instead of at the next refresh tick: a node two hops from
            // one that is shutting down otherwise keeps routing toward it for
            // up to a whole refresh interval. Only peers whose advertisement
            // actually differs are sent anything, and the peer that told us
            // is never told its own routes back, so this settles in one pass
            // along each path and cannot echo.
            self.broadcast_capabilities_if_changed().await;
        }
    }

    /// Run `accept_bi` on a connection we opened outbound, dispatching pushed
    /// streams (relay / directory / punch hint) exactly like the inbound path
    /// via [`dispatch_control_or_relay`]. This is what lets a node serve relay
    /// requests to a peer that dialed *it*, not only to peers it dialed.
    fn spawn_outbound_stream_acceptor(self: Arc<Self>, connection: Connection) {
        let mesh = Arc::clone(&self);
        tokio::spawn(async move {
            loop {
                match connection.accept_bi().await {
                    Ok((send, mut recv)) => {
                        let mesh_clone = Arc::clone(&mesh);
                        let conn_clone = connection.clone();
                        tokio::spawn(async move {
                            let (kind, data) = match read_classified_stream(&mut recv).await {
                                Ok(kd) => kd,
                                Err(e) => {
                                    tracing::debug!(
                                        error = %e,
                                        "dropping pushed stream on outbound connection",
                                    );
                                    return;
                                }
                            };
                            // A capability push on a connection we dialed is a
                            // refresh: the peer's model list changed since the
                            // exchange at connect time. Answer with ours and
                            // store theirs, otherwise our view of that peer
                            // stays frozen for the life of the connection.
                            if matches!(kind, StreamKind::Capability) {
                                mesh_clone
                                    .handle_capability_refresh(&conn_clone, send, &data)
                                    .await;
                                return;
                            }
                            mesh_clone
                                .dispatch_control_or_relay(&conn_clone, send, kind, &data)
                                .await;
                        });
                    }
                    Err(quinn::ConnectionError::ApplicationClosed(_))
                    | Err(quinn::ConnectionError::LocallyClosed) => break,
                    Err(e) => {
                        tracing::debug!(error = %e, "outbound stream acceptor exiting");
                        break;
                    }
                }
            }
        });
    }

    /// Connect to a peer using an invite code and persist the peers file.
    ///
    /// Rendezvous invites (`mesh3r-` form) take two hops: first to the
    /// rendezvous to look up the target's current address (and trigger
    /// a hole-punch hint to the target if both are behind NAT), then
    /// to the target itself. The redeemer pins the target's public key
    /// during the second hop's mTLS handshake, so a hostile rendezvous
    /// can only deny service, not impersonate the target.
    pub async fn connect_to_peer(
        self: &Arc<Self>,
        invite: &InviteData,
    ) -> Result<(), transport::TransportError> {
        if invite.via_rendezvous {
            self.connect_via_rendezvous(invite).await?;
        } else {
            self.connect_to_peer_inner(invite).await?;
        }
        self.save_peers().await;
        // Dialing out widens what we can reach, which our existing peers need
        // to know before they can route through us to the new one.
        self.broadcast_capabilities_if_changed().await;
        Ok(())
    }

    /// Implementation of the rendezvous invite redemption path.
    ///
    /// Connects to the rendezvous (the address in the invite) using the
    /// target's public key for TOFU admission, looks up the target via
    /// the directory protocol, then dials the looked-up address.
    /// Returns a transport error if the rendezvous is unreachable, the
    /// directory has no entry for the target, or the final dial fails.
    async fn connect_via_rendezvous(
        self: &Arc<Self>,
        invite: &InviteData,
    ) -> Result<(), transport::TransportError> {
        // The redeemer must already have a trusted connection to the
        // rendezvous so RequestConnect can travel over it. We don't
        // open a fresh blind connection here because pin-by-target's-key
        // would fail (rendezvous has its own key), and pinning by
        // rendezvous-key would require knowing it ahead of time.
        let snapshot = self.peers_snapshot().await;
        let rendezvous_conn = snapshot
            .values()
            .find(|p| p.addr == invite.addr)
            .map(|p| p.connection.clone());

        let conn = if let Some(c) = rendezvous_conn {
            c
        } else {
            return Err(transport::TransportError::Tls(format!(
                "rendezvous-brokered invite for {addr} but no open connection \
                 to that address; redeem a direct invite for the rendezvous \
                 first (e.g. `infermesh start --connect <direct-invite>`)",
                addr = invite.addr,
            )));
        };

        // RequestConnect triggers the directory to push a PunchHint to
        // the target via the target's existing registered connection.
        // The target's side immediately initiates connect_with toward
        // our observed address; we'll initiate toward the target's
        // address as soon as ConnectInitiated returns. Both directions
        // simultaneously open NAT bindings.
        let target_addr = crate::directory::send_request_connect(&conn, invite.public_key)
            .await
            .map_err(|e| {
                transport::TransportError::Tls(format!(
                    "rendezvous request_connect for target failed: {e}"
                ))
            })?;

        tracing::info!(
            rendezvous = %invite.addr,
            target_addr = %target_addr,
            "rendezvous brokered; initiating outbound connect_with",
        );

        // Brief pause so the target's PunchHint-driven outbound has a
        // moment to leave its NAT (creating a binding) before our own
        // packet arrives at its NAT. Without this, our packet may land
        // before the target's NAT has a mapping for us and get dropped.
        // 100ms is generous for LAN/local-relay rendezvouses; longer
        // would help on transcontinental rendezvouses but the QUIC
        // initial retry will paper over the difference.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let direct = InviteData {
            addr: target_addr,
            public_key: invite.public_key,
            expires_at: invite.expires_at,
            via_rendezvous: false,
        };
        self.connect_to_peer_inner(&direct).await
    }

    /// Accept incoming peer connections (run in a background task).
    pub async fn accept_connections(self: Arc<Self>) {
        tracing::info!(addr = %self.local_addr(), "accepting peer connections");
        while let Some(incoming) = self.endpoint.accept().await {
            let mesh = Arc::clone(&self);
            tokio::spawn(async move {
                match incoming.await {
                    Ok(connection) => {
                        if let Err(e) = Arc::clone(&mesh).handle_incoming(connection).await {
                            tracing::error!(error = %e, "error handling incoming connection");
                        }
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "failed to accept connection");
                    }
                }
            });
        }
    }

    /// Handle a new incoming QUIC connection.
    async fn handle_incoming(
        self: Arc<Self>,
        connection: Connection,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let remote_addr = transport::canonical_addr(connection.remote_address());
        tracing::info!(remote_addr = %remote_addr, "incoming connection");

        let mesh = Arc::clone(&self);
        let conn = connection.clone();

        tokio::spawn(async move {
            loop {
                match conn.accept_bi().await {
                    Ok((send, mut recv)) => {
                        let mesh_clone = Arc::clone(&mesh);
                        let conn_clone = conn.clone();

                        tokio::spawn(async move {
                            // Read only enough to classify the stream, then read
                            // the rest under a kind-appropriate cap: relay gets
                            // the full MAX_RELAY_BYTES budget; the tiny control
                            // streams (capability / directory / punch_hint) are
                            // bounded at NON_RELAY_MAX_BYTES. Modern peers carry an
                            // explicit `kind` discriminator in their first JSON
                            // line; legacy peers fall back to the structural rule
                            // (presence of method + stream means relay).
                            let (kind, data) = match read_classified_stream(&mut recv).await {
                                Ok(kd) => kd,
                                Err(e) => {
                                    tracing::warn!(
                                        remote_addr = %remote_addr,
                                        error = %e,
                                        "dropping incoming stream",
                                    );
                                    return;
                                }
                            };

                            // Relay / directory / punch-hint requests are served
                            // identically whether we dialed the peer or it
                            // dialed us. Capability is the one kind handled
                            // here, because the inbound path also registers the
                            // peer from its first capability exchange.
                            if !matches!(kind, StreamKind::Capability) {
                                mesh_clone
                                    .dispatch_control_or_relay(&conn_clone, send, kind, &data)
                                    .await;
                                return;
                            }

                            // A capability stream from a peer we already track
                            // is a refresh, not a new registration. Routing it
                            // through the registration path below would build a
                            // fresh ConnectedPeer and reset that peer's metrics,
                            // wiping its latency and failure history from the
                            // scorer on every refresh.
                            if let Some(key) = connection_peer_key(&conn_clone)
                                && mesh_clone
                                    .peers_snapshot()
                                    .await
                                    .get(&key)
                                    // Only when the entry we hold is still
                                    // usable. A peer that restarted dials in
                                    // on a new connection while we may still
                                    // hold its old, closed one; treating that
                                    // as a refresh kept the dead connection
                                    // and ignored the live one until the
                                    // health monitor's next sweep. A closed
                                    // entry falls through and is replaced.
                                    .is_some_and(|held| {
                                        held.connection.stable_id() == conn_clone.stable_id()
                                            || held.connection.close_reason().is_none()
                                    })
                            {
                                mesh_clone
                                    .handle_capability_refresh(&conn_clone, send, &data)
                                    .await;
                                return;
                            }

                            {
                                // First contact on an inbound connection.
                                // This is the first thing a new peer learns
                                // about us, so it is filtered like every
                                // later advertisement, not sent whole.
                                let our_caps = mesh_clone
                                    .outbound_capabilities_for_connection(
                                        connection_peer_key(&conn_clone).as_ref(),
                                    )
                                    .await;
                                match peer::handle_capability_exchange_data(send, &data, &our_caps)
                                    .await
                                {
                                    Ok(peer_caps) => {
                                        tracing::info!(
                                            peer = %peer_caps.node_name,
                                            "received capabilities from peer"
                                        );

                                        // Reject connections where the peer cert cannot be parsed.
                                        let peer_key = match conn_clone.peer_identity().and_then(
                                            |certs: Box<dyn std::any::Any>| {
                                                let certs = certs
                                                    .downcast::<Vec<CertificateDer<'static>>>()
                                                    .ok()?;
                                                certs
                                                    .first()
                                                    .and_then(|c| NodeCert::extract_public_key(c))
                                            },
                                        ) {
                                            Some(k) => k,
                                            None => {
                                                tracing::warn!(
                                                    remote_addr = %remote_addr,
                                                    "dropping inbound connection: could not extract peer public key",
                                                );
                                                conn_clone
                                                    .close(0u32.into(), b"no verifiable identity");
                                                return;
                                            }
                                        };

                                        mesh_clone.trusted_keys.write().insert(peer_key);

                                        // Prefer the peer's advertised listen port over the
                                        // ephemeral source port so the address we save is
                                        // reachable on reconnect.
                                        let saved_addr = match peer_caps.listen_port {
                                            Some(port) => SocketAddr::new(remote_addr.ip(), port),
                                            None => remote_addr,
                                        };

                                        let connected_peer = ConnectedPeer {
                                            connection: conn_clone,
                                            capabilities: Arc::new(peer_caps),
                                            public_key: peer_key,
                                            addr: saved_addr,
                                            metrics: Arc::new(PeerMetrics::new()),
                                        };

                                        let mut guard = mesh_clone.peers.write().await;
                                        let mut map = (**guard).clone();
                                        map.insert(peer_key, connected_peer);
                                        *guard = Arc::new(map);
                                        drop(guard);

                                        // Hot path: every new inbound peer would otherwise
                                        // serialize the whole peers file. Debounce instead.
                                        mesh_clone.request_save();

                                        // A new peer changes what we can reach,
                                        // so our existing peers' view of the
                                        // mesh is now stale. Spawned so a slow
                                        // push cannot hold up this accept loop.
                                        let advertiser = Arc::clone(&mesh_clone);
                                        tokio::spawn(async move {
                                            advertiser.broadcast_capabilities_if_changed().await;
                                        });
                                    }
                                    Err(e) => {
                                        crate::prom::CAPABILITY_EXCHANGE_FAILURES.inc();
                                        tracing::error!(error = %e, "capability exchange failed");
                                    }
                                }
                            }
                        });
                    }
                    Err(quinn::ConnectionError::ApplicationClosed(_)) => {
                        tracing::info!("peer disconnected");
                        break;
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "error accepting stream");
                        break;
                    }
                }
            }
        });

        Ok(())
    }

    /// Find peers that have the given model, sorted by routing score (best first).
    /// Model names are normalized so `llama3.2` and `llama3.2:latest` match.
    /// Equal-score peers are ordered randomly to spread load fairly.
    pub async fn find_peers_for_model(&self, model: &str) -> Vec<ConnectedPeer> {
        self.find_peers_for_model_with_caps(model, &[]).await
    }

    /// Like [`find_peers_for_model`](Self::find_peers_for_model), but when
    /// `required_caps` is non-empty it prefers peers whose matching model
    /// advertises all of them (e.g. `["vision"]` for a request carrying an
    /// image). If no name-matched peer advertises the capability, it falls
    /// back to all name-matched peers, so a mesh whose peers predate structured
    /// capability metadata still routes instead of failing.
    pub async fn find_peers_for_model_with_caps(
        &self,
        model: &str,
        required_caps: &[&str],
    ) -> Vec<ConnectedPeer> {
        let snapshot = self.peers_snapshot().await;
        let name_matched: Vec<ConnectedPeer> = snapshot
            .values()
            .filter(|p| {
                offers_models(p)
                    && p.capabilities
                        .models
                        .iter()
                        .any(|m| models_match(&m.name, model))
            })
            .cloned()
            .collect();

        let mut candidates = if required_caps.is_empty() {
            name_matched
        } else {
            let with_caps: Vec<ConnectedPeer> = name_matched
                .iter()
                .filter(|p| {
                    p.capabilities
                        .models
                        .iter()
                        .any(|m| models_match(&m.name, model) && m.has_capabilities(required_caps))
                })
                .cloned()
                .collect();
            // Prefer capability-matched peers; fall back to name-only matches
            // when none advertise the capability (older peers, or metadata not
            // populated) rather than dropping the request.
            if with_caps.is_empty() {
                name_matched
            } else {
                with_caps
            }
        };

        // Shuffle before stable-sort so equal scores are ordered randomly.
        candidates.shuffle(&mut rand::rng());
        let weights = &self.score_weights;
        candidates = rank_by_score(candidates, weights, model);

        // Fall back to peers that cannot serve the model themselves but can
        // reach it, appended after every direct candidate. Ordering matters:
        // a direct peer is always preferable to the same model an extra hop
        // away, so an indirect route is only tried once the direct ones are
        // exhausted, and only ever as a fallback rather than a preference.
        let mut indirect: Vec<ConnectedPeer> = snapshot
            .values()
            .filter(|p| {
                offers_models(p)
                    && !candidates.iter().any(|c| c.public_key == p.public_key)
                    && p.capabilities
                        .reachable
                        .iter()
                        .any(|r| models_match(&r.name, model))
            })
            .cloned()
            .collect();
        indirect.shuffle(&mut rand::rng());
        // Neutral score for unmeasured peers is taken within the indirect set
        // rather than across both: indirect routes are appended after every
        // direct one regardless, so the two sets never compete on score.
        //
        // No residency penalty here. What an intermediate peer holds in memory
        // says nothing about the node further along that actually serves the
        // model, so charging it for being cold would penalize the wrong
        // machine.
        let indirect_scores = effective_scores(&indirect, weights);
        let mut ranked: Vec<((u8, u64), ConnectedPeer)> = indirect
            .into_iter()
            .zip(indirect_scores)
            .map(|(p, score)| {
                // Nearest first, then by score, so a two-hop route is not
                // chosen over a one-hop one just because the far peer looks
                // faster.
                let hops = p
                    .capabilities
                    .reachable
                    .iter()
                    .filter(|r| models_match(&r.name, model))
                    .map(|r| r.hops)
                    .min()
                    .unwrap_or(u8::MAX);
                ((hops, score), p)
            })
            .collect();
        ranked.sort_by_key(|(key, _)| *key);
        candidates.extend(ranked.into_iter().map(|(_, p)| p));
        candidates
    }

    /// All models advertised by connected peers, each paired with the
    /// advertising node name and full capability metadata. Used to build the
    /// cross-mesh model catalog surfaced at `/v1/models`.
    pub async fn mesh_models_detailed(&self) -> Vec<(String, ModelCapability)> {
        let snapshot = self.peers_snapshot().await;
        let mut out = Vec::new();
        for peer in snapshot.values().filter(|p| offers_models(p)) {
            for model in &peer.capabilities.models {
                out.push((peer.capabilities.node_name.clone(), model.clone()));
            }
        }
        out
    }

    /// Models a connected peer does not serve itself but can reach, each paired
    /// with that peer's node name: the next hop a request would be sent to.
    ///
    /// Routing already falls back to these (`find_peers_for_model_with_caps`)
    /// and `/v1/status` already lists them (`all_mesh_models`). `/v1/models`
    /// did not, so a model the node would serve was missing from the one
    /// listing OpenAI clients build their model picker from.
    ///
    /// Unfiltered: a peer's reachable set includes models we serve ourselves
    /// and models another peer serves directly. The caller drops those, since
    /// it is the one that knows what is already listed.
    pub async fn mesh_models_reachable(&self) -> Vec<(String, String)> {
        let snapshot = self.peers_snapshot().await;
        let mut out = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for peer in snapshot.values().filter(|p| offers_models(p)) {
            let node = &peer.capabilities.node_name;
            for reachable in &peer.capabilities.reachable {
                if seen.insert((node.clone(), reachable.name.clone())) {
                    out.push((node.clone(), reachable.name.clone()));
                }
            }
        }
        out
    }

    /// Get list of all models available across the mesh.
    pub async fn all_mesh_models(&self) -> Vec<(String, String)> {
        let snapshot = self.peers_snapshot().await;
        let mut models = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for peer in snapshot.values().filter(|p| offers_models(p)) {
            for model in &peer.capabilities.models {
                if seen.insert(model.name.clone()) {
                    models.push((model.name.clone(), peer.capabilities.node_name.clone()));
                }
            }
        }
        // Models no peer serves directly but one can reach. Listed after the
        // direct ones and only when nothing closer offers them, so the entry
        // names the peer a request would actually be sent to. Without this a
        // model that routing can reach is invisible on /v1/status, which reads
        // as the request being impossible rather than indirect.
        //
        // Anything we serve ourselves is skipped. A peer advertises what it
        // can reach, which includes the models we told it about, so without
        // this filter our own models come back to us as detours through a peer
        // and read as if we needed one.
        let local: HashSet<String> = self
            .our_capabilities
            .read()
            .await
            .models
            .iter()
            .map(|m| m.name.clone())
            .collect();
        for peer in snapshot.values().filter(|p| offers_models(p)) {
            for reachable in &peer.capabilities.reachable {
                if local.contains(&reachable.name) {
                    continue;
                }
                if seen.insert(reachable.name.clone()) {
                    models.push((reachable.name.clone(), peer.capabilities.node_name.clone()));
                }
            }
        }
        models
    }

    /// The connected peer advertising `node_name`, if any. Used to target a
    /// peer by name for operations that are not model-routed (e.g. asking a
    /// specific peer to pull a model it does not yet serve). Node names are
    /// not guaranteed unique; the first match wins.
    pub async fn connected_peer_by_name(&self, node_name: &str) -> Option<ConnectedPeer> {
        self.peers_snapshot()
            .await
            .values()
            .find(|p| p.capabilities.node_name == node_name)
            .cloned()
    }

    /// Work out which node a pull addressed to `wanted` should land on, and
    /// which connected peer to send it through.
    ///
    /// `wanted` is a node name, a fingerprint, or a full public key. A
    /// directly connected node wins over a node further out, so a name that
    /// worked before neighbors were advertised still means the same machine.
    /// A node further out is one that a connected peer lists as its neighbor;
    /// that listing is the peer's claim, and the worst a false one can do is
    /// make the pull fail, because the node named is the only one that will
    /// act on it and it decides from our signature, not from the route.
    ///
    /// Names are not unique. When `wanted` matches more than one key the
    /// answer is an error rather than a guess, since guessing would download
    /// onto a machine the operator did not mean.
    pub async fn resolve_pull_target(&self, wanted: &str) -> Result<PullRoute, PullTargetError> {
        let snapshot = self.peers_snapshot().await;
        let self_key = self.identity.public_key_bytes();
        let live = |p: &&ConnectedPeer| p.connection.close_reason().is_none();

        let direct: Vec<&ConnectedPeer> = snapshot
            .values()
            .filter(live)
            .filter(|p| node_matches(wanted, &p.public_key, &p.capabilities.node_name))
            .collect();
        match direct.as_slice() {
            [only] => {
                return Ok(PullRoute {
                    via: (*only).clone(),
                    target: only.public_key,
                    target_name: only.capabilities.node_name.clone(),
                    direct: true,
                });
            }
            [] => {}
            many => {
                return Err(PullTargetError::Ambiguous(
                    many.iter()
                        .map(|p| describe_node(&p.capabilities.node_name, &p.public_key, None))
                        .collect(),
                ));
            }
        }

        // Nodes one hop out, keyed by public key so a node seen through two
        // peers is one candidate. The route kept is the first in node-name
        // order, which makes the choice stable from one call to the next.
        let mut via_sorted: Vec<&ConnectedPeer> = snapshot.values().filter(live).collect();
        via_sorted.sort_by(|a, b| a.capabilities.node_name.cmp(&b.capabilities.node_name));
        let mut further: Vec<([u8; 32], String, &ConnectedPeer)> = Vec::new();
        // With no hop budget a forwarded pull would be refused at the first
        // node, so nodes further out are not offered at all.
        if self.max_relay_hops > 0 {
            for via in via_sorted {
                for n in &via.capabilities.neighbors {
                    let Some(key) = infermesh_core::trust::hex_decode_32(&n.key) else {
                        continue;
                    };
                    if key == self_key
                        || snapshot.contains_key(&key)
                        || further.iter().any(|(k, _, _)| *k == key)
                    {
                        continue;
                    }
                    further.push((key, n.name.clone(), via));
                }
            }
        }

        let matches: Vec<&([u8; 32], String, &ConnectedPeer)> = further
            .iter()
            .filter(|(key, name, _)| node_matches(wanted, key, name))
            .collect();
        match matches.as_slice() {
            [(key, name, via)] => Ok(PullRoute {
                via: (*via).clone(),
                target: *key,
                target_name: name.clone(),
                direct: false,
            }),
            [] => {
                let mut known: Vec<String> = snapshot
                    .values()
                    .filter(live)
                    .map(|p| describe_node(&p.capabilities.node_name, &p.public_key, None))
                    .collect();
                known.sort();
                known.extend(further.iter().map(|(key, name, via)| {
                    describe_node(name, key, Some(&via.capabilities.node_name))
                }));
                Err(PullTargetError::NotFound(known))
            }
            many => Err(PullTargetError::Ambiguous(
                many.iter()
                    .map(|(key, name, via)| {
                        describe_node(name, key, Some(&via.capabilities.node_name))
                    })
                    .collect(),
            )),
        }
    }

    /// This node's public key as 64 hex chars, the form a trust grant takes.
    pub fn public_key_hex(&self) -> String {
        infermesh_core::trust::hex_encode_32(&self.identity.public_key_bytes())
    }

    /// All currently-connected peers. Used by operations that pick a target
    /// independent of which model a peer serves (e.g. a "pull anywhere").
    pub async fn all_connected_peers(&self) -> Vec<ConnectedPeer> {
        self.peers_snapshot().await.values().cloned().collect()
    }

    /// Get a snapshot of connected peers for status display. The trailing
    /// `String` is the peer's fingerprint (first 8 bytes of the public key,
    /// base58) so callers can address it for `remove_peer_by_fingerprint`.
    pub async fn connected_peers(&self) -> Vec<PeerStatus> {
        let peers = self.peers.read().await;
        let self_key = self.identity.public_key_bytes();
        peers
            .iter()
            .map(|(key, p)| {
                let resources = p.capabilities.resources.as_ref();
                let neighbors = p
                    .capabilities
                    .neighbors
                    .iter()
                    .filter_map(|n| {
                        let k = infermesh_core::trust::hex_decode_32(&n.key)?;
                        (k != self_key && !peers.contains_key(&k)).then(|| NeighborStatus {
                            node_name: n.name.clone(),
                            fingerprint: bs58::encode(&k[..8]).into_string(),
                            public_key: infermesh_core::trust::hex_encode_32(&k),
                        })
                    })
                    .collect();
                PeerStatus {
                    node_name: p.capabilities.node_name.clone(),
                    addr: p.addr,
                    models: p
                        .capabilities
                        .models
                        .iter()
                        .map(|m| m.name.clone())
                        .collect(),
                    metrics: p.metrics.snapshot(),
                    routing_score: p.metrics.score_with_weights(&self.score_weights),
                    fingerprint: bs58::encode(&key[..8]).into_string(),
                    accelerator: resources.and_then(|r| r.accelerator()),
                    loaded_models: resources
                        .map(|r| r.loaded.iter().map(|m| m.name.clone()).collect())
                        .unwrap_or_default(),
                    connected: p.connection.close_reason().is_none(),
                    accepting_requests: p.capabilities.accepting_requests,
                    neighbors,
                }
            })
            .collect()
    }

    /// Get the identity for invite code generation.
    pub fn identity(&self) -> &NodeIdentity {
        &self.identity
    }

    /// Build a relay header for a request this node originates, carrying
    /// signed provenance and a forward budget.
    ///
    /// The signature is what lets a responder several hops away authorize this
    /// node rather than whichever peer happened to carry the request, so every
    /// originated request signs, not only ones expected to be forwarded. The
    /// body must be the exact bytes that will be sent, because the signature
    /// binds them.
    pub fn signed_relay_header(
        &self,
        method: relay::RelayMethod,
        stream: bool,
        body: &[u8],
    ) -> relay::RelayHeader {
        relay::RelayHeader::new(method, stream).signed_by(
            self.identity.signing_key(),
            relay::now_unix(),
            body,
            self.max_relay_hops,
        )
    }

    /// Snapshot the live trust policy for display or editing.
    pub fn trust_policy(&self) -> Arc<infermesh_core::trust::TrustPolicy> {
        Arc::clone(&self.trust_policy.read())
    }

    /// Replace the live trust policy and persist it to `trust.toml` (when this
    /// node has a data directory). The in-memory swap happens only after a
    /// successful write, so a failed persist does not leave memory and disk
    /// diverged. Takes effect on the next inbound relay stream, no restart.
    pub fn set_and_save_trust_policy(
        &self,
        policy: infermesh_core::trust::TrustPolicy,
    ) -> std::io::Result<()> {
        if let Some(ref data_dir) = self.data_dir {
            let path = infermesh_core::trust::TrustPolicy::default_path(data_dir);
            policy.save(&path)?;
        }
        *self.trust_policy.write() = Arc::new(policy);
        Ok(())
    }

    /// Adopt `trust.toml` from disk if it has changed since `last_seen`.
    ///
    /// The daemon is not the only writer of this file. `infermesh trust` edits
    /// it out-of-process, and an operator or a config-management tool may
    /// rewrite it directly. Without this the daemon keeps whatever policy it
    /// read at startup, so a revoked peer stays served and the CLI's report of
    /// success is a lie about a security control.
    ///
    /// Returns the policy that is now live when it changed, so the caller can
    /// log the transition, and `None` when nothing was adopted.
    ///
    /// Failures here deliberately leave the running policy alone:
    ///
    /// - A parse error means an operator is mid-edit or has written something
    ///   invalid. Reverting to allow-all on a syntax error would be the exact
    ///   silent widening `TrustPolicy::load` already refuses to do at startup.
    /// - A deleted file is treated the same way. Absent means "default policy"
    ///   to a *starting* node, but for a running one it is far more likely to
    ///   be an accident mid-rewrite, and adopting the open default because a
    ///   file vanished is not a failure mode worth having.
    pub fn reload_trust_policy_if_changed(
        &self,
        last_seen: &mut Option<std::time::SystemTime>,
    ) -> Option<Arc<infermesh_core::trust::TrustPolicy>> {
        let data_dir = self.data_dir.as_ref()?;
        let path = infermesh_core::trust::TrustPolicy::default_path(data_dir);

        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        let Some(mtime) = mtime else {
            if last_seen.is_some() {
                tracing::warn!(
                    path = %path.display(),
                    "trust.toml is gone; keeping the policy already in effect"
                );
                *last_seen = None;
            }
            return None;
        };
        if *last_seen == Some(mtime) {
            return None;
        }

        match infermesh_core::trust::TrustPolicy::load(data_dir) {
            Ok(policy) => {
                *last_seen = Some(mtime);
                let policy = Arc::new(policy);
                *self.trust_policy.write() = Arc::clone(&policy);
                Some(policy)
            }
            Err(e) => {
                // Do not advance `last_seen`: the next tick retries, so a file
                // saved mid-edit is picked up once it parses.
                tracing::error!(
                    error = %e,
                    path = %path.display(),
                    "trust.toml changed but could not be loaded; \
                     keeping the policy already in effect"
                );
                None
            }
        }
    }

    /// True when a peer with this public key currently has an active
    /// connection. Used to skip re-dialing peers that LAN discovery or a
    /// reconnect already established.
    pub async fn is_peer_connected(&self, public_key: &[u8; 32]) -> bool {
        self.peers_snapshot().await.contains_key(public_key)
    }

    /// Save current peers to the peers file.
    pub async fn save_peers(&self) {
        let Some(ref data_dir) = self.data_dir else {
            return;
        };
        let path = PeersFile::default_path(data_dir);
        let snapshot = self.peers_snapshot().await;
        persist_connected_peers(&path, &snapshot, &self.peers_file_lock).await;
    }

    /// Admit every saved peer's key, without dialing anyone.
    ///
    /// Separate from [`Mesh::reconnect_saved_peers`] so a caller can do this
    /// part before it starts accepting connections and run the dials in the
    /// background. The dials can take a full connect timeout each when a
    /// peer is down; trusting the keys is a file read. Without this split, a
    /// saved peer that dialed in while the outbound attempts were still
    /// pending would be refused under `--no-tofu`.
    ///
    /// Returns the saved peers, or an empty list when there is no data
    /// directory, no file, or the file cannot be read.
    pub async fn trust_saved_peers(&self) -> Vec<crate::peers_file::SavedPeer> {
        let Some(ref data_dir) = self.data_dir else {
            return Vec::new();
        };
        let path = PeersFile::default_path(data_dir);
        let file = match PeersFile::load(&path).await {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(error = %e, "failed to load peers file");
                return Vec::new();
            }
        };
        let mut trusted = self.trusted_keys.write();
        for saved in &file.peers {
            trusted.insert(saved.public_key);
        }
        file.peers
    }

    /// Reconnect to all saved peers in parallel, with a per-peer timeout.
    /// Skips peers that are already connected. A peer that cannot be reached
    /// stays in the peers file and is dialed again by the health monitor.
    pub async fn reconnect_saved_peers(self: Arc<Self>, peer_timeout: Duration) {
        self.dial_saved_peers(peer_timeout, true).await;
    }

    /// Dial the saved peers that are not connected right now, as a periodic
    /// retry rather than at startup.
    ///
    /// This is what brings back a peer that was down for longer than one
    /// reconnect attempt: without it, a peer that was off when this node
    /// started, or that stayed down past the first redial, would only return
    /// if it happened to dial this node. Failures are logged at debug level,
    /// since a machine that is simply switched off would otherwise produce a
    /// warning on every cycle.
    pub async fn retry_saved_peers(self: Arc<Self>, peer_timeout: Duration) {
        self.dial_saved_peers(peer_timeout, false).await;
    }

    async fn dial_saved_peers(self: Arc<Self>, peer_timeout: Duration, first_attempt: bool) {
        // Trusts the saved keys first, so the server verifier admits these
        // peers before any outbound connection is attempted. Harmless when
        // the caller has already done it.
        let saved_peers = self.trust_saved_peers().await;
        if saved_peers.is_empty() {
            return;
        }

        // Filter out peers that are already connected.
        let to_reconnect: Vec<_> = {
            let peers = self.peers.read().await;
            saved_peers
                .into_iter()
                .filter(|saved| {
                    if peers.contains_key(&saved.public_key) {
                        tracing::debug!(
                            peer = %saved.node_name,
                            addr = %saved.addr,
                            "peer already connected, skipping"
                        );
                        false
                    } else {
                        true
                    }
                })
                .collect()
        };

        if to_reconnect.is_empty() {
            return;
        }

        if first_attempt {
            tracing::info!(count = to_reconnect.len(), "reconnecting to saved peers");
        } else {
            tracing::debug!(count = to_reconnect.len(), "retrying saved peers");
        }

        let mut set: JoinSet<(String, SocketAddr, Result<(), transport::TransportError>)> =
            JoinSet::new();

        for saved in to_reconnect {
            let mesh_clone = Arc::clone(&self);
            let invite = InviteData::new(saved.addr, saved.public_key);
            let name = saved.node_name;
            let addr = saved.addr;

            set.spawn(async move {
                let result = match tokio::time::timeout(
                    peer_timeout,
                    mesh_clone.connect_to_peer_inner(&invite),
                )
                .await
                {
                    Ok(inner) => inner,
                    Err(_) => Err(transport::TransportError::Tls(
                        "connection timed out".into(),
                    )),
                };
                (name, addr, result)
            });
        }

        while let Some(task_result) = set.join_next().await {
            match task_result {
                Ok((name, addr, Ok(()))) => {
                    crate::prom::RECONNECT_ATTEMPTS_TOTAL
                        .with_label_values(&["success"])
                        .inc();
                    tracing::info!(peer = %name, addr = %addr, "reconnected to peer");
                }
                Ok((name, addr, Err(e))) => {
                    crate::prom::RECONNECT_ATTEMPTS_TOTAL
                        .with_label_values(&["failure"])
                        .inc();
                    if first_attempt {
                        tracing::warn!(peer = %name, addr = %addr, error = %e, "failed to reconnect; will keep retrying");
                    } else {
                        tracing::debug!(peer = %name, addr = %addr, error = %e, "saved peer still unreachable");
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "reconnect task panicked");
                }
            }
        }

        // Persist the updated peer list once after all reconnects complete.
        self.save_peers().await;
    }

    /// Get a cheap Arc snapshot of the peers map (for health checking).
    /// Acquires the read lock only long enough to clone the inner Arc.
    pub async fn peers_snapshot(&self) -> PeerTable {
        Arc::clone(&*self.peers.read().await)
    }

    /// Whether `key` is currently in the in-memory trusted-key set consulted
    /// by the inbound TLS verifier. Exposed for diagnostics and tests.
    pub fn is_key_trusted(&self, key: &[u8; 32]) -> bool {
        self.trusted_keys.read().contains(key)
    }

    /// Reconcile the in-memory trusted-key set against the authoritative
    /// sources: peers saved in `peers.json` plus the keys backing currently
    /// active connections.
    ///
    /// `trusted_keys` is otherwise insert-only, TOFU and outbound admissions
    /// accumulate and are never revoked, so `infermesh peers remove` (which
    /// rewrites `peers.json` out-of-process) and a later switch to `--no-tofu`
    /// have no effect on an already-admitted key until the daemon restarts.
    /// Pruning to `saved ∪ active` means a key the operator removed (and that
    /// is not currently connected) stops passing the verifier within one
    /// reconcile interval, and the set stays bounded on a long-running daemon.
    ///
    /// Keys backing live connections are always retained so an in-flight peer
    /// is never locked out mid-session. A failed/corrupt `peers.json` read is
    /// treated as "unknown" and skips pruning, so a transient IO error cannot
    /// transiently de-trust every saved peer.
    pub async fn reconcile_trusted_keys(&self) {
        let Some(ref data_dir) = self.data_dir else {
            return;
        };
        let path = PeersFile::default_path(data_dir);
        let saved: HashSet<[u8; 32]> = match PeersFile::load(&path).await {
            Ok(file) => file.peers.iter().map(|p| p.public_key).collect(),
            Err(e) => {
                tracing::debug!(error = %e, "trusted-key reconcile: cannot read peers file; skipping");
                return;
            }
        };
        let active: HashSet<[u8; 32]> = self.peers_snapshot().await.keys().copied().collect();

        let mut trusted = self.trusted_keys.write();
        let before = trusted.len();
        trusted.retain(|k| saved.contains(k) || active.contains(k));
        // Defensive: ensure every authoritative key is present even if an
        // insert was somehow missed.
        trusted.extend(saved.iter().chain(active.iter()).copied());
        let removed = before.saturating_sub(trusted.len());
        if removed > 0 {
            tracing::debug!(
                removed,
                remaining = trusted.len(),
                "reconciled trusted keys against peers.json + active connections",
            );
        }
    }

    /// Spawn the background task that periodically reconciles the trusted-key
    /// set (see [`Mesh::reconcile_trusted_keys`]). No-op for in-memory meshes
    /// (no data directory means no `peers.json` to reconcile against).
    pub fn spawn_trusted_keys_reconciler(self: &Arc<Self>) {
        if self.data_dir.is_none() {
            return;
        }
        let mesh = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(TRUSTED_KEYS_RECONCILE_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip the immediate first tick; the set was just built at startup.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                mesh.reconcile_trusted_keys().await;
            }
        });
    }

    /// Remove a peer from the active peers map without touching the peers
    /// file, but only if the currently-stored connection is still the dead one
    /// identified by `expected_stable_id`.
    ///
    /// The health monitor snapshots the map, then removes dead peers one by
    /// one while reconnect attempts run. Between the snapshot and the removal,
    /// the same peer can re-establish via an inbound connection, which
    /// installs a fresh live `ConnectedPeer` under the same key (with a new
    /// `Connection`, hence a new `stable_id`). Guarding on the id ensures we
    /// only evict the connection we actually observed as closed, never a
    /// freshly-reconnected healthy one.
    pub async fn remove_peer_active_only(&self, key: &[u8; 32], expected_stable_id: usize) {
        let mut guard = self.peers.write().await;
        match guard.get(key) {
            Some(peer) if peer.connection.stable_id() == expected_stable_id => {}
            _ => return,
        }
        let mut map = (**guard).clone();
        map.remove(key);
        *guard = Arc::new(map);
    }

    /// Remove a peer identified by its fingerprint (first 8 bytes of the
    /// public key, base58, as shown by `peers list` and the dashboard) from
    /// both the live connection table and the saved peers file, closing its
    /// connection. Returns the removed peer's full public key, or `None` if no
    /// active or saved peer matched.
    ///
    /// Operator-initiated, so it evicts regardless of connection stable id
    /// (unlike `remove_peer_active_only`, which only drops a specifically
    /// observed-dead connection). Reconciles the trusted-key set afterward so
    /// a removed peer cannot immediately re-admit itself.
    pub async fn remove_peer_by_fingerprint(&self, fingerprint: &str) -> Option<[u8; 32]> {
        // Match against active connections first, then the saved file so a
        // known-but-disconnected peer can still be forgotten.
        let mut found = {
            let guard = self.peers.read().await;
            guard
                .keys()
                .find(|k| bs58::encode(&k[..8]).into_string() == fingerprint)
                .copied()
        };
        if found.is_none()
            && let Some(ref data_dir) = self.data_dir
        {
            let path = PeersFile::default_path(data_dir);
            let _guard = self.peers_file_lock.lock().await;
            let file = PeersFile::load(&path).await.unwrap_or_default();
            found = file
                .peers
                .iter()
                .find(|p| bs58::encode(&p.public_key[..8]).into_string() == fingerprint)
                .map(|p| p.public_key);
        }
        let key = found?;

        // Evict the active connection if present, closing it so the peer sees
        // a clean shutdown rather than a silent stall.
        {
            let mut guard = self.peers.write().await;
            let mut map = (**guard).clone();
            if let Some(peer) = map.remove(&key) {
                peer.connection.close(0u32.into(), b"removed by operator");
            }
            *guard = Arc::new(map);
        }

        // Drop it from the saved file so it is not reconnected on restart.
        if let Some(ref data_dir) = self.data_dir {
            let path = PeersFile::default_path(data_dir);
            let _guard = self.peers_file_lock.lock().await;
            let mut file = PeersFile::load(&path).await.unwrap_or_default();
            file.peers.retain(|p| p.public_key != key);
            if let Err(e) = file.save(&path).await {
                tracing::error!(error = %e, "failed to persist peer removal");
            }
        }

        // Prune trusted keys so a --no-tofu node won't re-admit the removed
        // peer and a TOFU node requires a fresh invite to re-add it.
        self.reconcile_trusted_keys().await;

        Some(key)
    }

    /// Attempt to reconnect a single previously-connected peer.
    /// Returns true if the reconnect succeeded.
    pub async fn try_reconnect(
        self: &Arc<Self>,
        addr: std::net::SocketAddr,
        public_key: [u8; 32],
        timeout: std::time::Duration,
    ) -> bool {
        let invite = InviteData::new(addr, public_key);
        let outcome = tokio::time::timeout(timeout, self.connect_to_peer_inner(&invite)).await;
        let success = matches!(&outcome, Ok(Ok(())));
        crate::prom::RECONNECT_ATTEMPTS_TOTAL
            .with_label_values(&[if success { "success" } else { "failure" }])
            .inc();
        match outcome {
            Ok(Ok(())) => {
                self.save_peers().await;
                true
            }
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "reconnect attempt failed");
                false
            }
            Err(_) => {
                tracing::debug!("reconnect attempt timed out");
                false
            }
        }
    }

    /// Persist a peer's info to the saved peers file even if the peer is not
    /// currently active. Used by the health monitor to keep disconnected peers
    /// in the file so they are retried on the next cycle. Holds the peers-file
    /// lock for the full read-modify-write so it cannot race with save_peers.
    pub async fn retain_peer_in_file(
        &self,
        addr: std::net::SocketAddr,
        public_key: [u8; 32],
        node_name: &str,
    ) {
        let Some(ref data_dir) = self.data_dir else {
            return;
        };
        let path = PeersFile::default_path(data_dir);

        let _guard = self.peers_file_lock.lock().await;
        let mut file = PeersFile::load(&path).await.unwrap_or_default();
        file.add_peer(SavedPeer {
            addr,
            public_key,
            node_name: node_name.to_string(),
        });
        if let Err(e) = file.save(&path).await {
            tracing::error!(error = %e, "failed to persist disconnected peer");
        }
    }

    /// Get the count of connected peers.
    pub async fn peer_count(&self) -> usize {
        self.peers.read().await.len()
    }
}

#[cfg(test)]
mod stream_classification_tests {
    use super::*;

    fn line(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(b'\n');
        v.push(b'{'); // any trailing body byte; classifier only needs the header
        v
    }

    #[test]
    fn explicit_relay_kind_classifies_as_relay() {
        let data = line(r#"{"kind":"relay","method":"chat","stream":false}"#);
        assert_eq!(classify_incoming_stream(&data), Some(StreamKind::Relay));
    }

    #[test]
    fn explicit_capability_kind_classifies_as_capability() {
        let data =
            line(r#"{"kind":"capability","node_name":"n","models":[],"accepting_requests":true}"#);
        assert_eq!(
            classify_incoming_stream(&data),
            Some(StreamKind::Capability)
        );
    }

    #[test]
    fn legacy_relay_without_kind_uses_structural_detection() {
        let data = line(r#"{"method":"chat","stream":true}"#);
        assert_eq!(classify_incoming_stream(&data), Some(StreamKind::Relay));
    }

    #[test]
    fn legacy_capability_without_kind_uses_structural_detection() {
        let data = line(r#"{"node_name":"n","models":[],"accepting_requests":true}"#);
        assert_eq!(
            classify_incoming_stream(&data),
            Some(StreamKind::Capability)
        );
    }

    #[test]
    fn unknown_kind_is_rejected() {
        let data = line(r#"{"kind":"future-thing","method":"chat","stream":true}"#);
        assert_eq!(classify_incoming_stream(&data), None);
    }

    #[test]
    fn no_newline_returns_none() {
        let data = b"{\"kind\":\"relay\"".to_vec();
        assert_eq!(classify_incoming_stream(&data), None);
    }

    #[test]
    fn invalid_json_returns_none() {
        let data = b"not json\n".to_vec();
        assert_eq!(classify_incoming_stream(&data), None);
    }
}

#[cfg(test)]
mod punch_guard_tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn loopback_and_unspecified_and_link_local_are_forbidden() {
        assert!(is_punch_target_forbidden_from_remote(&IpAddr::V4(
            Ipv4Addr::LOCALHOST
        )));
        assert!(is_punch_target_forbidden_from_remote(&IpAddr::V4(
            Ipv4Addr::UNSPECIFIED
        )));
        // 169.254.0.0/16 link-local.
        assert!(is_punch_target_forbidden_from_remote(&IpAddr::V4(
            Ipv4Addr::new(169, 254, 1, 2)
        )));
        assert!(is_punch_target_forbidden_from_remote(&IpAddr::V6(
            Ipv6Addr::LOCALHOST
        )));
        assert!(is_punch_target_forbidden_from_remote(&IpAddr::V6(
            Ipv6Addr::UNSPECIFIED
        )));
        // fe80::/10 link-local.
        assert!(is_punch_target_forbidden_from_remote(&IpAddr::V6(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)
        )));
    }

    #[test]
    fn public_and_private_lan_targets_are_allowed() {
        // Public address brokered by a remote rendezvous: fine.
        assert!(!is_punch_target_forbidden_from_remote(&IpAddr::V4(
            Ipv4Addr::new(203, 0, 113, 7)
        )));
        // Private LAN ranges must stay allowed; same-LAN meshes are a
        // primary use case for hole punching.
        assert!(!is_punch_target_forbidden_from_remote(&IpAddr::V4(
            Ipv4Addr::new(192, 168, 1, 50)
        )));
        assert!(!is_punch_target_forbidden_from_remote(&IpAddr::V4(
            Ipv4Addr::new(10, 0, 0, 9)
        )));
    }
}

#[async_trait::async_trait]
impl relay::RelayForwarder for Mesh {
    /// Relay a request onward to a peer that can serve `model`.
    ///
    /// Candidates come from the same scorer the originator uses, so a
    /// forwarded request lands on the peer this node would have picked for
    /// itself. Each candidate already on the request's path is skipped: the
    /// hop budget alone would stop a loop eventually, but only after burning a
    /// round trip at every node in the cycle.
    async fn forward(
        &self,
        header: &relay::RelayHeader,
        body: &[u8],
        model: &str,
    ) -> Result<quinn::RecvStream, relay::RelayError> {
        let mut last: Option<relay::RelayError> = None;
        for peer in self.find_peers_for_model(model).await {
            let hex = infermesh_crypto::provenance::hex_encode(&peer.public_key);
            if header.path.iter().any(|p| p == &hex) {
                continue;
            }
            match relay::send_relay_request(&peer.connection, header, body).await {
                Ok(recv) => return Ok(recv),
                Err(e) => {
                    tracing::debug!(
                        peer = %peer.capabilities.node_name,
                        error = %e,
                        "forward candidate failed, trying the next",
                    );
                    last = Some(e);
                }
            }
        }
        Err(last
            .unwrap_or_else(|| relay::RelayError::Upstream(format!("no peer can serve '{model}'"))))
    }
    /// Relay a request to the directly connected peer it is addressed to.
    ///
    /// Exactly that peer or nothing: a pull says which machine should hold
    /// the model, so there is no next-best candidate to fall back on.
    async fn forward_to(
        &self,
        header: &relay::RelayHeader,
        body: &[u8],
        target: &[u8; 32],
    ) -> Result<quinn::RecvStream, relay::RelayError> {
        let snapshot = self.peers_snapshot().await;
        let Some(peer) = snapshot
            .get(target)
            .filter(|p| p.connection.close_reason().is_none())
        else {
            return Err(relay::RelayError::TargetUnreachable(
                "the target node is not connected to this node".into(),
            ));
        };
        relay::send_relay_request(&peer.connection, header, body).await
    }
}

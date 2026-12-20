use crate::prom::record_relay;
use infermesh_core::backend::{Backend, BackendError};
use infermesh_core::ollama_types::{OllamaChatRequest, OllamaEmbedRequest, OllamaGenerateRequest};
use infermesh_core::trust::{RateLimiter, TrustDecision, TrustPolicy};
use quinn::{Connection, VarInt};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;
use tokio_stream::StreamExt;
use tracing::Instrument;

/// The Ollama API call this relay request targets. Centralizing the wire
/// strings here means callers cannot misspell "chat" / "generate" / "embed".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayMethod {
    Chat,
    Generate,
    Embed,
    /// Ask the peer to provision (download/warm) a model on its backend and
    /// stream the pull progress back. Gated by the same trust policy as
    /// inference: a peer must be allowed to use the model to request its pull.
    Pull,
}

impl RelayMethod {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            RelayMethod::Chat => "chat",
            RelayMethod::Generate => "generate",
            RelayMethod::Embed => "embed",
            RelayMethod::Pull => "pull",
        }
    }
}

/// Body of a `pull` relay request: the model to provision and the node that
/// should end up holding it. Sent as the single JSON payload after the relay
/// header.
///
/// The originator's provenance signature covers a hash of this body, so the
/// target and the model are bound to the originator and to the signature's
/// timestamp. A forwarder cannot point a signed pull at a different node or
/// swap the model without invalidating it.
#[derive(Debug, Serialize, Deserialize)]
pub struct PullRequestBody {
    pub model: String,
    /// Public key (64 hex chars) of the node that should download the model.
    /// A node that receives a pull naming another node forwards it if that
    /// node is one of its direct peers. Absent from a node that predates
    /// forwarded pulls, which can only mean "the node I am connected to".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// Pulls one originator may start on this node per minute. A pull is a
/// multi-gigabyte download, so this is far below any inference rate limit; it
/// applies on top of the grant's own `rate_per_minute`.
pub const PULL_REQUESTS_PER_MINUTE: u32 = 10;

#[derive(Error, Debug)]
pub enum RelayError {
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
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Upstream error: {0}")]
    Upstream(String),
    /// The peer is not allowed to invoke the requested model under the
    /// responder's trust policy, or the per-peer rate limit was hit.
    /// The stream is reset with a code the originator decodes into a
    /// 403/429 instead of a generic 502.
    #[error("Denied: {0}")]
    Denied(String),
    /// The request itself was malformed or named a method we do not serve.
    /// Reset with `RESET_BAD_REQUEST` so the originator can tell this apart
    /// from a failure of our backend.
    #[error("Bad relay request: {0}")]
    BadRequest(String),
    /// The per-originator pull budget is spent.
    #[error("Rate limited")]
    RateLimited,
    /// A node we forwarded to reset the stream. Carries that node's code so
    /// the reason reaches the originator unchanged: a trust denial two hops
    /// away must arrive as a denial, not as "the forwarder's backend failed".
    #[error("Forwarded request was refused downstream (code {0})")]
    ForwardedReset(u32),
    /// The originator holds no grant with `allow_pull` covering the model on
    /// this node. Kept apart from `Denied` so the originator can be told
    /// which permission is missing rather than a bare trust refusal.
    #[error("Pull not permitted: {0}")]
    PullNotPermitted(String),
    /// A pull named a node this node is not connected to, or cannot forward
    /// to under the hop budget and loop guard.
    #[error("Pull target unreachable: {0}")]
    TargetUnreachable(String),
}

/// Stream reset codes carried over QUIC when the responder cannot serve a
/// relay request. The originator inspects `ReadError::Reset(code)` and maps
/// these to OpenAI-style HTTP error responses.
///
/// Without a code the responder can only drop the stream, which the
/// originator sees as a bare EOF and reports as a response-parsing failure.
/// That points the operator at the wire when the real fault is one hop away,
/// so every responder-side failure gets a code.
pub const RESET_DENIED: u32 = 1;
pub const RESET_RATE_LIMITED: u32 = 2;
/// The responder's own backend failed (unreachable, 5xx, timed out).
pub const RESET_UPSTREAM: u32 = 3;
/// The responder could not parse or dispatch the request.
pub const RESET_BAD_REQUEST: u32 = 4;
/// The originator lacks the pull permission (`allow_pull`) on the responder.
pub const RESET_PULL_NOT_PERMITTED: u32 = 5;
/// The responder was asked to pass a pull on to a node it cannot reach.
pub const RESET_TARGET_UNREACHABLE: u32 = 6;

/// Why a peer reset our stream. Decoded from the QUIC reset code so the proxy
/// can report the actual cause instead of a generic 502.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayResetKind {
    /// Responder's trust policy refused the request.
    Denied,
    /// Responder's per-peer rate limit was exhausted.
    RateLimited,
    /// Responder reached us fine but its own backend failed.
    UpstreamFailed,
    /// Responder rejected the request as malformed or unsupported.
    BadRequest,
    /// Responder has no grant letting us pull that model onto it.
    PullNotPermitted,
    /// A forwarding node could not reach the node the pull was addressed to.
    TargetUnreachable,
}

/// Reset code to send for `e`, or `None` when the stream was already reset
/// with a more specific code (the trust checks reset before returning).
fn reset_code_for(e: &RelayError) -> Option<u32> {
    match e {
        RelayError::Denied(_) => None,
        RelayError::RateLimited => Some(RESET_RATE_LIMITED),
        RelayError::Json(_) | RelayError::BadRequest(_) => Some(RESET_BAD_REQUEST),
        // Pass the downstream node's reason straight through.
        RelayError::ForwardedReset(code) => Some(*code),
        RelayError::PullNotPermitted(_) => Some(RESET_PULL_NOT_PERMITTED),
        RelayError::TargetUnreachable(_) => Some(RESET_TARGET_UNREACHABLE),
        _ => Some(RESET_UPSTREAM),
    }
}

/// Re-exported so callers in other crates can classify quinn errors
/// without depending on quinn directly.
pub use quinn::{ReadError, ReadToEndError};

/// If `e` is a stream reset with a recognized code, return the corresponding
/// kind. All other read errors return None and the caller falls back to the
/// generic 502 path.
pub fn classify_read_error(e: &quinn::ReadError) -> Option<RelayResetKind> {
    if let quinn::ReadError::Reset(code) = e {
        return match code.into_inner() as u32 {
            RESET_DENIED => Some(RelayResetKind::Denied),
            RESET_RATE_LIMITED => Some(RelayResetKind::RateLimited),
            RESET_UPSTREAM => Some(RelayResetKind::UpstreamFailed),
            RESET_BAD_REQUEST => Some(RelayResetKind::BadRequest),
            RESET_PULL_NOT_PERMITTED => Some(RelayResetKind::PullNotPermitted),
            RESET_TARGET_UNREACHABLE => Some(RelayResetKind::TargetUnreachable),
            _ => None,
        };
    }
    None
}

/// Same classification for `read_to_end` errors. Unwraps the inner
/// `ReadError` when present.
pub fn classify_read_to_end_error(e: &quinn::ReadToEndError) -> Option<RelayResetKind> {
    if let quinn::ReadToEndError::Read(inner) = e {
        return classify_read_error(inner);
    }
    None
}

/// Authorization context attached to one inbound relay stream. Mesh
/// builds this per accepted bi-stream using the peer's mTLS-verified
/// public key plus the node's shared policy + rate-limiter state.
pub struct PeerAuth {
    pub peer: [u8; 32],
    pub policy: Arc<TrustPolicy>,
    pub rate_limiter: Arc<RateLimiter>,
    /// Separate budget for model pulls, keyed by originator. See
    /// [`PULL_REQUESTS_PER_MINUTE`].
    pub pull_rate_limiter: Arc<RateLimiter>,
}

/// Decide which identity a relay request is authorized as.
///
/// A direct request authorizes as the peer on the connection, which mTLS has
/// already authenticated. A request carrying signed provenance authorizes as
/// the verified originator instead, so a forwarder cannot lend its own trust
/// to a peer the responder would refuse. A signature that does not verify is a
/// bad request rather than a silent downgrade to the connection peer: falling
/// back would hand an attacker exactly the laundering path this closes.
fn authorized_principal(
    header: &RelayHeader,
    body: &[u8],
    auth: &PeerAuth,
    now_unix: u64,
) -> Result<[u8; 32], RelayError> {
    let (Some(origin), Some(sig), Some(ts)) = (
        header.origin.as_deref(),
        header.origin_sig.as_deref(),
        header.origin_ts,
    ) else {
        // No provenance: a peer predating multi-hop, or a direct request that
        // did not sign. Authorize the connection, exactly as before.
        return Ok(auth.peer);
    };
    infermesh_crypto::provenance::verify_request(origin, sig, ts, now_unix, &header.method, body)
        .map_err(|e| RelayError::BadRequest(format!("relay provenance rejected: {e}")))
}

/// Forward a relay request this node cannot serve to a peer that can.
///
/// Implemented by `Mesh`. The indirection keeps routing and peer-table types
/// out of this module, which otherwise knows only about streams and backends.
#[async_trait::async_trait]
pub trait RelayForwarder: Send + Sync {
    /// Open a relay to a peer that can serve `model` and return its response
    /// stream. `header` already carries the decremented hop budget and the
    /// extended path, so the next node can apply its own loop check.
    async fn forward(
        &self,
        header: &RelayHeader,
        body: &[u8],
        model: &str,
    ) -> Result<quinn::RecvStream, RelayError>;

    /// Open a relay to the directly connected peer whose key is `target` and
    /// return its response stream. Used for requests addressed to a machine
    /// rather than to whoever serves a model (a pull). Fails with
    /// [`RelayError::TargetUnreachable`] when `target` is not a live peer.
    async fn forward_to(
        &self,
        header: &RelayHeader,
        body: &[u8],
        target: &[u8; 32],
    ) -> Result<quinn::RecvStream, RelayError>;
}

/// What this node needs in order to forward on someone else's behalf: its own
/// key, for the loop-detection path, and the forwarder itself.
pub struct ForwardContext<'a> {
    pub self_key: [u8; 32],
    pub forwarder: &'a dyn RelayForwarder,
}

/// Wall-clock seconds, for provenance timestamps.
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Wire-level discriminator value carried in the first JSON line of every
/// new outbound stream. Receivers check this field first to decide whether
/// the stream is a relay request or a capability handshake; legacy peers
/// without `kind` fall back to structural detection.
pub const KIND_RELAY: &str = "relay";
pub const KIND_CAPABILITY: &str = "capability";
pub const KIND_DIRECTORY: &str = "directory";
/// Stream kind for the rendezvous-initiated hole-punching coordinator.
/// The rendezvous pushes a single `PunchHint` JSON line on a new bi-stream
/// to a registered peer when another peer asks to be brokered. See
/// `infermesh_net::directory` and the docs/DEPLOYMENT.md section on NAT
/// traversal.
pub const KIND_PUNCH_HINT: &str = "punch_hint";

/// Header sent at the start of a relay stream to identify the request type.
#[derive(Debug, Serialize, Deserialize)]
pub struct RelayHeader {
    /// Discriminator pinning the stream type. Always "relay" for new senders.
    /// Legacy senders omitted this field; deserialization defaults to
    /// "relay" because RelayHeader's required fields (method+stream) already
    /// uniquely identify the message.
    #[serde(default = "default_relay_kind")]
    pub kind: String,
    /// One of "chat", "generate", "embed". Build via RelayMethod::as_wire_str
    /// at the call site so the value is checked at compile time.
    pub method: String,
    /// Whether to stream the response
    pub stream: bool,
    /// Originator's request id, carried so the responder can join its log
    /// lines to the same trace context. Optional for backward compatibility
    /// with peers that predate cross-node tracing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,

    // ── Signed provenance (multi-hop) ──
    //
    // mTLS authenticates the peer on the connection, which is the originator
    // only while every relay is one hop. Once a node can forward, the
    // responder must authorize the true originator instead, or a peer it
    // denies could launder a request through a peer it trusts. These fields
    // carry that proof. All are optional so a peer predating multi-hop still
    // interoperates: its requests simply authorize as the connection peer.
    /// Originator's public key, 64 hex characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Unix seconds when the originator signed. Bounds signature replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_ts: Option<u64>,
    /// Ed25519 signature over the originator, timestamp, method, and a hash
    /// of the body. 128 hex characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_sig: Option<String>,
    /// Remaining forward budget. `None` or `0` means serve locally or fail;
    /// never forward. Decremented on each hop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hops_remaining: Option<u8>,
    /// Node keys already on the path, as 64-hex. A node that finds itself
    /// here refuses rather than forwarding into a cycle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
}

fn default_relay_kind() -> String {
    KIND_RELAY.to_string()
}

impl RelayHeader {
    pub fn new(method: RelayMethod, stream: bool) -> Self {
        Self {
            kind: KIND_RELAY.to_string(),
            method: method.as_wire_str().to_string(),
            stream,
            request_id: None,
            origin: None,
            origin_ts: None,
            origin_sig: None,
            hops_remaining: None,
            path: Vec::new(),
        }
    }

    /// Attach signed provenance and a forward budget.
    ///
    /// Only the originator calls this. A forwarder copies the fields through
    /// unchanged (see [`forwarded`]) so the signature stays valid: it is the
    /// originator's identity the responder must authorize, not the hop's.
    pub fn signed_by(
        mut self,
        key: &ed25519_dalek::SigningKey,
        now_unix: u64,
        body: &[u8],
        max_hops: u8,
    ) -> Self {
        let origin = key.verifying_key().to_bytes();
        self.origin_sig = Some(infermesh_crypto::provenance::sign_request(
            key,
            now_unix,
            &self.method,
            body,
        ));
        let origin_hex = infermesh_crypto::provenance::hex_encode(&origin);
        // Seed the path with ourselves. We have already established we cannot
        // serve this request, so a forwarder sending it back here would burn a
        // round trip to learn the same thing, and would spend hop budget that
        // a node which can actually serve it needs.
        self.path.push(origin_hex.clone());
        self.origin = Some(origin_hex);
        self.origin_ts = Some(now_unix);
        self.hops_remaining = Some(max_hops);
        self
    }

    /// Derive the header for one forward hop: same signed provenance, one
    /// less hop of budget, and this node appended to the path so a later hop
    /// can detect a cycle.
    ///
    /// Returns `None` when the budget is exhausted or `self_key` is already on
    /// the path, which are the two conditions under which forwarding must stop.
    pub fn forwarded(&self, self_key: &[u8; 32]) -> Option<Self> {
        let remaining = self.hops_remaining?;
        let self_hex = infermesh_crypto::provenance::hex_encode(self_key);
        if remaining == 0 || self.path.iter().any(|p| p == &self_hex) {
            return None;
        }
        let mut path = self.path.clone();
        path.push(self_hex);
        Some(Self {
            kind: self.kind.clone(),
            method: self.method.clone(),
            stream: self.stream,
            request_id: self.request_id.clone(),
            origin: self.origin.clone(),
            origin_ts: self.origin_ts,
            origin_sig: self.origin_sig.clone(),
            hops_remaining: Some(remaining - 1),
            path,
        })
    }

    /// Attach the originator's request id to this header so the responder
    /// can pick it up and log against the same trace.
    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }
}

/// Send an inference request to a peer and return the raw response bytes.
/// For non-streaming: returns the complete Ollama JSON response.
/// For streaming: returns a RecvStream that yields NDJSON lines.
pub async fn send_relay_request(
    conn: &Connection,
    header: &RelayHeader,
    body: &[u8],
) -> Result<quinn::RecvStream, RelayError> {
    let (mut send, recv) = conn.open_bi().await?;

    let header_json = serde_json::to_vec(header)?;
    let mut header_bytes = Vec::with_capacity(header_json.len() + 1);
    header_bytes.extend_from_slice(&header_json);
    header_bytes.push(b'\n');
    send.write_all(&header_bytes).await?;

    send.write_all(body).await?;
    send.finish()?;

    Ok(recv)
}

/// Maximum size of a relay stream's request body. Matches the proxy's
/// MAX_REQUEST_BODY_BYTES so anything we accept locally we can also forward.
pub const MAX_RELAY_BYTES: usize = 32 * 1024 * 1024;

/// Maximum size of a non-streaming response body read from a peer's relay
/// stream. Inference responses are typically a few hundred KB; 10 MB is the
/// safety upper bound.
pub const MAX_RELAY_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

/// Handle a relay request from pre-read data using the responder's local
/// backend. The wire format on the relay is Ollama-flavored regardless
/// of which backend the responder runs (this keeps the protocol stable);
/// the Backend impl translates to whatever its target inference server
/// actually speaks.
///
/// `auth` carries the responder's per-peer authorization context. Pass
/// `None` for trusted local invocations (tests, in-process calls); pass
/// `Some` for every cross-peer relay so the trust policy and rate
/// limiter both apply.
pub async fn handle_relay_request_data(
    send: quinn::SendStream,
    data: &[u8],
    backend: &Arc<dyn Backend>,
    auth: Option<&PeerAuth>,
    forward: Option<&ForwardContext<'_>>,
) -> Result<(), RelayError> {
    let start = Instant::now();
    let newline_pos = data
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| RelayError::BadRequest("No header found".into()))?;
    let header: RelayHeader = serde_json::from_slice(&data[..newline_pos])?;
    let method_label = header.method.clone();
    let body = &data[newline_pos + 1..];

    // Enter a span keyed on the originator's request id (if it supplied one)
    // so the responder's relay logs join the same trace as the originator.
    let request_id = header.request_id.as_deref().unwrap_or("local").to_string();
    let span = tracing::info_span!(
        "mesh_relay",
        request_id = %request_id,
        method = %header.method,
        stream = header.stream,
        backend = backend.kind(),
    );

    let mut send = send;
    // Resolve who this request is authorized as before touching the backend.
    // For a forwarded request that is the verified originator, not the peer
    // that handed it to us.
    let result = match auth
        .map(|a| authorized_principal(&header, body, a, now_unix()))
        .transpose()
    {
        Ok(principal) => {
            let principal = principal.unwrap_or([0u8; 32]);
            relay_through_backend(&mut send, &header, body, backend, auth, &principal, forward)
                .instrument(span)
                .await
        }
        Err(e) => Err(e),
    };

    // Tell the originator *why* we could not serve it. Dropping the stream
    // instead surfaces on their side as an EOF mid-parse, which reads as a
    // protocol fault rather than a failure on this node.
    if let Err(ref e) = result
        && let Some(code) = reset_code_for(e)
    {
        let _ = send.reset(VarInt::from_u32(code));
    }

    record_relay(&method_label, result.is_ok(), start.elapsed().as_secs_f64());
    result
}

async fn relay_through_backend(
    send: &mut quinn::SendStream,
    header: &RelayHeader,
    body: &[u8],
    backend: &Arc<dyn Backend>,
    auth: Option<&PeerAuth>,
    principal: &[u8; 32],
    forward: Option<&ForwardContext<'_>>,
) -> Result<(), RelayError> {
    let method = header.method.as_str();
    tracing::debug!(method = %method, backend = backend.kind(), "relaying request to backend");

    match method {
        "chat" => {
            let req: OllamaChatRequest = serde_json::from_slice(body)?;
            authorize(send, auth, principal, &req.model)?;
            let served = backend.chat(&req).await;
            stream_or_forward(send, served, header, body, &req.model, forward).await?;
        }
        "generate" => {
            let req: OllamaGenerateRequest = serde_json::from_slice(body)?;
            authorize(send, auth, principal, &req.model)?;
            let served = backend.generate(&req).await;
            stream_or_forward(send, served, header, body, &req.model, forward).await?;
        }
        "embed" => {
            let req: OllamaEmbedRequest = serde_json::from_slice(body)?;
            authorize(send, auth, principal, &req.model)?;
            match backend.embed(&req).await {
                // Embeddings are non-streaming; emit the JSON as a single
                // payload. The originating peer reads it via
                // read_to_end(MAX_RELAY_RESPONSE_BYTES), so no NDJSON
                // framing is needed here.
                Ok(resp) => send.write_all(&serde_json::to_vec(&resp)?).await?,
                Err(e) if may_forward(&e) => {
                    forward_or(send, e, header, body, &req.model, forward).await?
                }
                Err(e) => return Err(map_backend_err(e)),
            }
        }
        "pull" => {
            let req: PullRequestBody = serde_json::from_slice(body)?;
            let target = match req.target.as_deref() {
                Some(hex) => Some(infermesh_crypto::provenance::hex_decode_32(hex).ok_or_else(
                    || RelayError::BadRequest("pull target is not a 32-byte hex key".into()),
                )?),
                None => None,
            };
            // Addressed to another node: pass it on rather than act on it. A
            // pull names the machine that should end up holding the model, so
            // it is only ever forwarded to exactly that machine, never to
            // whichever peer happens to be convenient.
            if let (Some(target), Some(ctx)) = (target, forward)
                && target != ctx.self_key
            {
                // This node's own policy still applies to the originator: a
                // peer we would not serve does not get to use us as a path.
                authorize(send, auth, principal, &req.model)?;
                forward_pull(send, header, body, &target, ctx).await?;
                send.finish()?;
                return Ok(());
            }
            // A pull that reached us through another node must say it was
            // meant for us. Without that, a forwarder holding a signed pull
            // for one node could replay it at any other node the originator
            // is allowed to provision.
            if let Some(a) = auth
                && a.peer != *principal
                && target.is_none()
            {
                return Err(RelayError::BadRequest(
                    "a forwarded pull must name its target node".into(),
                ));
            }
            // A pull writes to this node's disk, a stronger capability than
            // running a model, so it needs its own explicit permission. The
            // open default never grants it.
            authorize_pull(auth, principal, &req.model)?;
            let mut stream = backend.pull(&req.model).await.map_err(map_backend_err)?;
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(RelayError::from)?;
                send.write_all(&bytes).await?;
            }
        }
        other => return Err(RelayError::BadRequest(format!("Unknown method: {other}"))),
    }
    send.finish()?;

    Ok(())
}

/// Stream a backend response to `send`, or, when this node does not serve the
/// model, relay a peer's response through instead.
async fn stream_or_forward(
    send: &mut quinn::SendStream,
    served: Result<infermesh_core::backend::BackendStream, BackendError>,
    header: &RelayHeader,
    body: &[u8],
    model: &str,
    forward: Option<&ForwardContext<'_>>,
) -> Result<(), RelayError> {
    match served {
        Ok(mut stream) => {
            while let Some(chunk) = stream.next().await {
                send.write_all(&chunk.map_err(RelayError::from)?).await?;
            }
            Ok(())
        }
        Err(e) if may_forward(&e) => forward_or(send, e, header, body, model, forward).await,
        Err(e) => Err(map_backend_err(e)),
    }
}

/// Whether a local failure leaves the request free to go to another peer.
///
/// Either this node does not have the model, or its backend could not be
/// reached at all, which is the standing state of a node run only to relay.
/// In both cases nothing here has started generating. A backend that was
/// reached and then failed is different: the request may have run, so that
/// error goes back to the caller instead of being retried elsewhere.
fn may_forward(e: &BackendError) -> bool {
    e.is_model_not_found() || e.is_unreachable()
}

/// Forward `model` onward and pipe the peer's bytes back, or surface `local`
/// when forwarding is not possible.
///
/// Not being able to forward is the normal case, not an error path: a request
/// with no hop budget left, from a peer predating multi-hop, or arriving at a
/// node with no onward route all end here and get the error this node saw
/// locally, which is what the caller would have seen before.
async fn forward_or(
    send: &mut quinn::SendStream,
    local: BackendError,
    header: &RelayHeader,
    body: &[u8],
    model: &str,
    forward: Option<&ForwardContext<'_>>,
) -> Result<(), RelayError> {
    let Some(ctx) = forward else {
        return Err(map_backend_err(local));
    };
    // Applies the hop budget and refuses a path we are already on.
    let Some(next) = header.forwarded(&ctx.self_key) else {
        return Err(map_backend_err(local));
    };

    let mut recv = match ctx.forwarder.forward(&next, body, model).await {
        Ok(recv) => recv,
        // No onward peer, or the hop failed. Report what this node itself saw
        // rather than a forwarding detail the caller cannot act on.
        Err(e) => {
            tracing::debug!(model = %model, error = %e, "no usable forward for relay request");
            return Err(map_backend_err(local));
        }
    };

    tracing::info!(
        model = %model,
        hops_left = next.hops_remaining.unwrap_or(0),
        "forwarding relay request to a peer that can serve it",
    );
    pipe_forwarded(send, &mut recv).await
}

/// Copy a forwarded response back to the stream it was requested on.
async fn pipe_forwarded(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
) -> Result<(), RelayError> {
    let mut buf = vec![0u8; 8192];
    loop {
        match recv.read(&mut buf).await {
            Ok(Some(n)) if n > 0 => send.write_all(&buf[..n]).await?,
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(e) => {
                // A reset from downstream carries the real reason (denied,
                // rate limited, its backend failed). Relay that code onward
                // rather than flattening it into our own upstream error, or
                // the originator is told the wrong node is at fault.
                if let quinn::ReadError::Reset(code) = e {
                    return Err(RelayError::ForwardedReset(code.into_inner() as u32));
                }
                return Err(RelayError::Upstream(format!(
                    "forwarded relay read error: {e}"
                )));
            }
        }
    }
    Ok(())
}

/// Pass a pull on to the directly connected node it is addressed to and pipe
/// that node's progress back.
///
/// The same hop budget and loop guard as forwarded inference apply, through
/// [`RelayHeader::forwarded`]. The target makes its own decision from the
/// originator's signature, so forwarding lends the originator nothing.
async fn forward_pull(
    send: &mut quinn::SendStream,
    header: &RelayHeader,
    body: &[u8],
    target: &[u8; 32],
    ctx: &ForwardContext<'_>,
) -> Result<(), RelayError> {
    let Some(next) = header.forwarded(&ctx.self_key) else {
        return Err(RelayError::TargetUnreachable(
            "no hop budget left, or the request has already passed through this node".into(),
        ));
    };
    let mut recv = ctx.forwarder.forward_to(&next, body, target).await?;
    tracing::info!(
        target_node = %infermesh_core::trust::hex_encode_32(target),
        hops_left = next.hops_remaining.unwrap_or(0),
        "forwarding model pull to the node it is addressed to",
    );
    pipe_forwarded(send, &mut recv).await
}

/// Decide whether `principal` may have this node download `model`, then
/// charge the request against its rate limits.
fn authorize_pull(
    auth: Option<&PeerAuth>,
    principal: &[u8; 32],
    model: &str,
) -> Result<(), RelayError> {
    let Some(auth) = auth else {
        return Ok(());
    };
    if let TrustDecision::Deny(reason) = auth.policy.evaluate_pull(principal, model) {
        tracing::warn!(
            peer = %infermesh_core::trust::hex_encode_32(principal),
            model = %model,
            reason = %reason,
            "denied model pull",
        );
        return Err(RelayError::PullNotPermitted(reason));
    }
    // The pull budget is checked first so that a pull refused for it does not
    // also spend one of the peer's inference requests.
    let within_budget = auth
        .pull_rate_limiter
        .try_acquire(principal, PULL_REQUESTS_PER_MINUTE)
        && auth
            .policy
            .rate_limit_for(principal)
            .is_none_or(|cap| auth.rate_limiter.try_acquire(principal, cap));
    if !within_budget {
        tracing::warn!(
            peer = %infermesh_core::trust::hex_encode_32(principal),
            "rate limited model pull",
        );
        return Err(RelayError::RateLimited);
    }
    Ok(())
}

/// Apply the trust policy + rate limiter to `(peer, model)`. On deny,
/// resets the stream with a code the originator decodes into a clean
/// 403 (`RESET_DENIED`) or 429 (`RESET_RATE_LIMITED`) instead of a
/// generic relay error.
fn authorize(
    send: &mut quinn::SendStream,
    auth: Option<&PeerAuth>,
    principal: &[u8; 32],
    model: &str,
) -> Result<(), RelayError> {
    let Some(auth) = auth else {
        return Ok(());
    };
    match auth.policy.evaluate(principal, model) {
        TrustDecision::Allow => {}
        TrustDecision::Deny(reason) => {
            let _ = send.reset(VarInt::from_u32(RESET_DENIED));
            tracing::warn!(
                peer = %infermesh_core::trust::hex_encode_32(principal),
                model = %model,
                reason = %reason,
                "denied relay request",
            );
            return Err(RelayError::Denied(reason));
        }
    }
    if let Some(cap) = auth.policy.rate_limit_for(principal)
        && !auth.rate_limiter.try_acquire(principal, cap)
    {
        let _ = send.reset(VarInt::from_u32(RESET_RATE_LIMITED));
        tracing::warn!(
            peer = %infermesh_core::trust::hex_encode_32(principal),
            cap = cap,
            "rate limited relay request",
        );
        return Err(RelayError::Denied("rate limit exceeded".into()));
    }
    Ok(())
}

/// Map a `BackendError` to the upstream-flavored `RelayError` variant
/// that the existing wire protocol uses. Preserves the error message
/// so the originator's log entry carries the backend's reason text.
fn map_backend_err(e: BackendError) -> RelayError {
    match e {
        BackendError::Api { status, body } => RelayError::Upstream(format!("{status}: {body}")),
        other => RelayError::Upstream(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_request(method: &str, stream: bool, body: &[u8]) -> Vec<u8> {
        let header = RelayHeader {
            kind: KIND_RELAY.to_string(),
            method: method.to_string(),
            stream,
            request_id: None,
            origin: None,
            origin_ts: None,
            origin_sig: None,
            hops_remaining: None,
            path: Vec::new(),
        };
        let mut data = serde_json::to_vec(&header).unwrap();
        data.push(b'\n');
        data.extend_from_slice(body);
        data
    }

    #[test]
    fn relay_header_with_request_id_serializes_field() {
        let header = RelayHeader::new(RelayMethod::Chat, false).with_request_id("req_abc");
        let json = serde_json::to_string(&header).unwrap();
        assert!(json.contains("\"request_id\":\"req_abc\""));
    }

    #[test]
    fn relay_header_without_request_id_omits_field_on_wire() {
        let header = RelayHeader::new(RelayMethod::Chat, false);
        let json = serde_json::to_string(&header).unwrap();
        assert!(!json.contains("request_id"));
    }

    #[test]
    fn relay_header_legacy_decode_treats_missing_request_id_as_none() {
        let json = r#"{"method":"chat","stream":false}"#;
        let decoded: RelayHeader = serde_json::from_str(json).unwrap();
        assert!(decoded.request_id.is_none());
    }

    #[test]
    fn relay_header_includes_explicit_kind_on_serialize() {
        let header = RelayHeader::new(RelayMethod::Chat, true);
        let json = serde_json::to_string(&header).unwrap();
        assert!(json.contains("\"kind\":\"relay\""));
    }

    #[test]
    fn relay_header_legacy_decode_defaults_kind() {
        let json = r#"{"method":"chat","stream":false}"#;
        let decoded: RelayHeader = serde_json::from_str(json).unwrap();
        assert_eq!(decoded.kind, KIND_RELAY);
    }

    fn test_auth(connection_peer: [u8; 32]) -> PeerAuth {
        PeerAuth {
            peer: connection_peer,
            policy: Arc::new(TrustPolicy::allow_all()),
            rate_limiter: Arc::new(RateLimiter::new()),
            pull_rate_limiter: Arc::new(RateLimiter::new()),
        }
    }

    #[test]
    fn unsigned_request_authorizes_as_the_connection_peer() {
        // Backward compatibility: a peer predating multi-hop sends no
        // provenance and must keep working exactly as before.
        let header = RelayHeader::new(RelayMethod::Chat, false);
        let auth = test_auth([9u8; 32]);
        let got = authorized_principal(&header, b"body", &auth, 1000).unwrap();
        assert_eq!(got, [9u8; 32]);
    }

    #[test]
    fn signed_request_authorizes_as_the_origin_not_the_carrier() {
        // The laundering case. B hands us a request C signed; the trust check
        // must see C, because B's own grants must not extend to C.
        let c = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let body = b"{\"model\":\"m\"}";
        let header = RelayHeader::new(RelayMethod::Chat, false).signed_by(&c, 1000, body, 2);

        // The connection belongs to B, a different key entirely.
        let auth = test_auth([1u8; 32]);
        let got = authorized_principal(&header, body, &auth, 1000).unwrap();
        assert_eq!(
            got,
            c.verifying_key().to_bytes(),
            "a forwarded request must authorize as its originator",
        );
        assert_ne!(got, [1u8; 32], "and never as the peer that carried it");
    }

    #[test]
    fn forged_provenance_is_rejected_not_downgraded() {
        // A tampered signature must fail closed. Falling back to the
        // connection peer would restore the very laundering path this closes,
        // because an attacker could attach a junk signature and be judged as
        // itself while still claiming someone else's identity upstream.
        let c = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let body = b"{\"model\":\"m\"}";
        let mut header = RelayHeader::new(RelayMethod::Chat, false).signed_by(&c, 1000, body, 2);
        header.origin_sig = Some("00".repeat(64));

        let auth = test_auth([1u8; 32]);
        let err = authorized_principal(&header, body, &auth, 1000)
            .expect_err("a bad signature must not authorize");
        assert!(matches!(err, RelayError::BadRequest(_)));
        assert_eq!(
            reset_code_for(&err),
            Some(RESET_BAD_REQUEST),
            "and it must be reported as a bad request, not an upstream failure",
        );
    }

    #[test]
    fn provenance_is_bound_to_the_body() {
        // A carrier must not be able to keep a captured signature and swap the
        // body underneath it.
        let c = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let header = RelayHeader::new(RelayMethod::Chat, false).signed_by(&c, 1000, b"original", 2);
        let auth = test_auth([1u8; 32]);
        assert!(authorized_principal(&header, b"original", &auth, 1000).is_ok());
        assert!(
            authorized_principal(&header, b"swapped", &auth, 1000).is_err(),
            "signature must not survive a body swap",
        );
    }

    #[test]
    fn forwarding_decrements_budget_and_records_the_path() {
        let me = [3u8; 32];
        let header = RelayHeader::new(RelayMethod::Chat, false);
        // No budget means no forwarding at all.
        assert!(header.forwarded(&me).is_none());

        let header = RelayHeader {
            hops_remaining: Some(2),
            ..RelayHeader::new(RelayMethod::Chat, false)
        };
        let once = header.forwarded(&me).expect("budget of 2 allows a hop");
        assert_eq!(once.hops_remaining, Some(1));
        assert_eq!(once.path.len(), 1);

        let twice = once
            .forwarded(&[4u8; 32])
            .expect("budget of 1 allows a hop");
        assert_eq!(twice.hops_remaining, Some(0));
        assert_eq!(twice.path.len(), 2);

        assert!(
            twice.forwarded(&[5u8; 32]).is_none(),
            "an exhausted budget must stop forwarding",
        );
    }

    #[test]
    fn forwarding_refuses_to_revisit_a_node() {
        // Loop protection: the hop budget alone would still let a request
        // bounce between two nodes until it expired, burning work each time.
        let me = [3u8; 32];
        let header = RelayHeader {
            hops_remaining: Some(5),
            ..RelayHeader::new(RelayMethod::Chat, false)
        };
        let once = header.forwarded(&me).unwrap();
        assert!(
            once.forwarded(&me).is_none(),
            "a node already on the path must refuse to forward again",
        );
    }

    #[test]
    fn the_originator_is_on_the_path_from_the_start() {
        // Without this the first forwarder sees an empty path and may hand the
        // request straight back to the node that sent it, which has already
        // established it cannot serve the model.
        let b = ed25519_dalek::SigningKey::from_bytes(&[11u8; 32]);
        let b_hex = infermesh_crypto::provenance::hex_encode(&b.verifying_key().to_bytes());
        let header = RelayHeader::new(RelayMethod::Chat, false).signed_by(&b, 1000, b"body", 2);

        assert_eq!(header.path, vec![b_hex.clone()]);

        // A forwards; the originator is still excluded as a candidate, and the
        // originator itself would refuse to forward a request that came back.
        let hop = header.forwarded(&[3u8; 32]).unwrap();
        assert!(hop.path.contains(&b_hex));
        assert!(
            hop.forwarded(&b.verifying_key().to_bytes()).is_none(),
            "a request must not be forwarded on by the node that originated it",
        );
    }

    #[test]
    fn forwarding_preserves_the_originator_signature() {
        let c = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let body = b"{\"model\":\"m\"}";
        let header = RelayHeader::new(RelayMethod::Chat, false).signed_by(&c, 1000, body, 2);
        let hop = header.forwarded(&[3u8; 32]).unwrap();

        assert_eq!(hop.origin, header.origin);
        assert_eq!(hop.origin_sig, header.origin_sig);
        assert_eq!(hop.origin_ts, header.origin_ts);

        // And it still verifies at the far end, as the originator.
        let auth = test_auth([1u8; 32]);
        assert_eq!(
            authorized_principal(&hop, body, &auth, 1000).unwrap(),
            c.verifying_key().to_bytes(),
        );
    }

    #[test]
    fn reset_codes_are_distinct_and_stable() {
        // These travel on the wire between versions, so the values matter.
        let codes = [
            RESET_DENIED,
            RESET_RATE_LIMITED,
            RESET_UPSTREAM,
            RESET_BAD_REQUEST,
        ];
        assert_eq!(codes, [1, 2, 3, 4]);
        let unique: std::collections::HashSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), codes.len(), "reset codes must be distinct");
    }

    #[test]
    fn upstream_failure_resets_with_the_upstream_code() {
        // The whole point of #103: a backend failure must carry a code rather
        // than closing the stream, which read as an EOF parse error.
        assert_eq!(
            reset_code_for(&RelayError::Upstream("backend is down".into())),
            Some(RESET_UPSTREAM),
        );
        assert_eq!(
            reset_code_for(&RelayError::Io(std::io::Error::other("boom"))),
            Some(RESET_UPSTREAM),
        );
    }

    #[test]
    fn malformed_requests_reset_with_the_bad_request_code() {
        assert_eq!(
            reset_code_for(&RelayError::BadRequest("Unknown method: nope".into())),
            Some(RESET_BAD_REQUEST),
        );
        let json_err = serde_json::from_str::<RelayHeader>("not json").unwrap_err();
        assert_eq!(
            reset_code_for(&RelayError::Json(json_err)),
            Some(RESET_BAD_REQUEST),
        );
    }

    #[test]
    fn a_downstream_refusal_keeps_its_reason_through_a_forward() {
        // A denial two hops away must reach the originator as a denial. If the
        // forwarder flattened it into its own upstream error, the operator
        // would be told the middle node's backend broke, which is both wrong
        // and points the investigation at the wrong machine.
        for code in [
            RESET_DENIED,
            RESET_RATE_LIMITED,
            RESET_UPSTREAM,
            RESET_BAD_REQUEST,
        ] {
            assert_eq!(
                reset_code_for(&RelayError::ForwardedReset(code)),
                Some(code),
                "code {code} must pass through a forward unchanged",
            );
        }
    }

    #[test]
    fn denial_does_not_get_reset_twice() {
        // authorize() already reset the stream with DENIED or RATE_LIMITED;
        // overwriting it would lose which of the two it was.
        assert_eq!(reset_code_for(&RelayError::Denied("nope".into())), None);
    }

    #[test]
    fn every_reset_code_round_trips_through_classification() {
        use quinn::VarInt;
        for (code, want) in [
            (RESET_DENIED, RelayResetKind::Denied),
            (RESET_RATE_LIMITED, RelayResetKind::RateLimited),
            (RESET_UPSTREAM, RelayResetKind::UpstreamFailed),
            (RESET_BAD_REQUEST, RelayResetKind::BadRequest),
        ] {
            let e = quinn::ReadError::Reset(VarInt::from_u32(code));
            assert_eq!(classify_read_error(&e), Some(want), "code {code}");
            let wrapped =
                quinn::ReadToEndError::Read(quinn::ReadError::Reset(VarInt::from_u32(code)));
            assert_eq!(classify_read_to_end_error(&wrapped), Some(want));
        }
        // An unrecognized code (a newer peer, or an unrelated reset) must fall
        // back to the generic path rather than being misreported.
        let unknown = quinn::ReadError::Reset(VarInt::from_u32(9999));
        assert_eq!(classify_read_error(&unknown), None);
    }

    #[test]
    fn relay_method_pull_wire_string() {
        assert_eq!(RelayMethod::Pull.as_wire_str(), "pull");
        let header = RelayHeader::new(RelayMethod::Pull, true);
        assert_eq!(header.method, "pull");
        assert!(header.stream);
    }

    #[test]
    fn pull_request_body_roundtrip() {
        let body = PullRequestBody {
            model: "qwen2.5-coder".to_string(),
            target: Some("ab".repeat(32)),
        };
        let bytes = serde_json::to_vec(&body).unwrap();
        let back: PullRequestBody = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.model, "qwen2.5-coder");
        assert_eq!(back.target, body.target);
    }

    #[test]
    fn pull_request_body_target_is_optional_on_the_wire() {
        // From a node that predates forwarded pulls: no target field.
        let old: PullRequestBody = serde_json::from_slice(br#"{"model":"m"}"#).unwrap();
        assert_eq!(old.target, None);
        // And nothing new is sent when there is no target to name.
        let json = serde_json::to_string(&PullRequestBody {
            model: "m".to_string(),
            target: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"model":"m"}"#);
    }

    #[test]
    fn pull_refusals_have_their_own_reset_codes() {
        assert_eq!(
            reset_code_for(&RelayError::PullNotPermitted("x".into())),
            Some(RESET_PULL_NOT_PERMITTED)
        );
        assert_eq!(
            reset_code_for(&RelayError::TargetUnreachable("x".into())),
            Some(RESET_TARGET_UNREACHABLE)
        );
        assert_eq!(
            reset_code_for(&RelayError::RateLimited),
            Some(RESET_RATE_LIMITED)
        );
        let e = quinn::ReadError::Reset(VarInt::from_u32(RESET_PULL_NOT_PERMITTED));
        assert_eq!(
            classify_read_error(&e),
            Some(RelayResetKind::PullNotPermitted)
        );
        let e = quinn::ReadError::Reset(VarInt::from_u32(RESET_TARGET_UNREACHABLE));
        assert_eq!(
            classify_read_error(&e),
            Some(RelayResetKind::TargetUnreachable)
        );
    }

    #[test]
    fn relay_header_chat_roundtrip() {
        let data = make_request("chat", false, b"{}");
        let newline = data.iter().position(|&b| b == b'\n').unwrap();
        let header: RelayHeader = serde_json::from_slice(&data[..newline]).unwrap();
        assert_eq!(header.method, "chat");
        assert!(!header.stream);
    }

    #[test]
    fn relay_header_generate_stream_roundtrip() {
        let data = make_request("generate", true, b"{}");
        let newline = data.iter().position(|&b| b == b'\n').unwrap();
        let header: RelayHeader = serde_json::from_slice(&data[..newline]).unwrap();
        assert_eq!(header.method, "generate");
        assert!(header.stream);
    }

    #[test]
    fn invalid_json_header_rejected() {
        let data = b"not json\n{}";
        let newline = data.iter().position(|&b| b == b'\n').unwrap();
        let result: Result<RelayHeader, _> = serde_json::from_slice(&data[..newline]);
        assert!(result.is_err());
    }

    #[test]
    fn missing_stream_field_rejected() {
        let data = b"{\"method\":\"chat\"}\n{}";
        let newline = data.iter().position(|&b| b == b'\n').unwrap();
        let result: Result<RelayHeader, _> = serde_json::from_slice(&data[..newline]);
        assert!(result.is_err());
    }

    #[test]
    fn missing_method_field_rejected() {
        let data = b"{\"stream\":false}\n{}";
        let newline = data.iter().position(|&b| b == b'\n').unwrap();
        let result: Result<RelayHeader, _> = serde_json::from_slice(&data[..newline]);
        assert!(result.is_err());
    }

    #[test]
    fn empty_json_rejected() {
        let data = b"{}\n{}";
        let newline = data.iter().position(|&b| b == b'\n').unwrap();
        let result: Result<RelayHeader, _> = serde_json::from_slice(&data[..newline]);
        assert!(result.is_err());
    }

    #[test]
    fn wrong_types_rejected() {
        let data = b"{\"method\":123,\"stream\":\"yes\"}\n{}";
        let newline = data.iter().position(|&b| b == b'\n').unwrap();
        let result: Result<RelayHeader, _> = serde_json::from_slice(&data[..newline]);
        assert!(result.is_err());
    }
}

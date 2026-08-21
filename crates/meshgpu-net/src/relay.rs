use crate::prom::record_relay;
use meshgpu_core::backend::{Backend, BackendError};
use meshgpu_core::ollama_types::{OllamaChatRequest, OllamaEmbedRequest, OllamaGenerateRequest};
use meshgpu_core::trust::{RateLimiter, TrustDecision, TrustPolicy};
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

/// Body of a `pull` relay request: the model to provision on the peer. Sent
/// as the single JSON payload after the relay header.
#[derive(Debug, Serialize, Deserialize)]
pub struct PullRequestBody {
    pub model: String,
}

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
}

/// Reset code to send for `e`, or `None` when the stream was already reset
/// with a more specific code (the trust checks reset before returning).
fn reset_code_for(e: &RelayError) -> Option<u32> {
    match e {
        RelayError::Denied(_) => None,
        RelayError::Json(_) | RelayError::BadRequest(_) => Some(RESET_BAD_REQUEST),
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
/// `meshgpu_net::directory` and the docs/DEPLOYMENT.md section on NAT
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
        }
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
    let result = relay_through_backend(&mut send, &header.method, body, backend, auth)
        .instrument(span)
        .await;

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
    method: &str,
    body: &[u8],
    backend: &Arc<dyn Backend>,
    auth: Option<&PeerAuth>,
) -> Result<(), RelayError> {
    tracing::debug!(method = %method, backend = backend.kind(), "relaying request to backend");

    match method {
        "chat" => {
            let req: OllamaChatRequest = serde_json::from_slice(body)?;
            authorize(send, auth, &req.model)?;
            let mut stream = backend.chat(&req).await.map_err(map_backend_err)?;
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(RelayError::from)?;
                send.write_all(&bytes).await?;
            }
        }
        "generate" => {
            let req: OllamaGenerateRequest = serde_json::from_slice(body)?;
            authorize(send, auth, &req.model)?;
            let mut stream = backend.generate(&req).await.map_err(map_backend_err)?;
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(RelayError::from)?;
                send.write_all(&bytes).await?;
            }
        }
        "embed" => {
            let req: OllamaEmbedRequest = serde_json::from_slice(body)?;
            authorize(send, auth, &req.model)?;
            let resp = backend.embed(&req).await.map_err(map_backend_err)?;
            // Embeddings are non-streaming; emit the JSON as a single
            // payload. The originating peer reads it via
            // read_to_end(MAX_RELAY_RESPONSE_BYTES), so no NDJSON
            // framing is needed here.
            let bytes = serde_json::to_vec(&resp)?;
            send.write_all(&bytes).await?;
        }
        "pull" => {
            let req: PullRequestBody = serde_json::from_slice(body)?;
            // A pull provisions a model on the responder's disk, so it is
            // gated by the same (peer, model) trust check as invocation: a
            // peer allowed to use the model may ask us to make it available.
            authorize(send, auth, &req.model)?;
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

/// Apply the trust policy + rate limiter to `(peer, model)`. On deny,
/// resets the stream with a code the originator decodes into a clean
/// 403 (`RESET_DENIED`) or 429 (`RESET_RATE_LIMITED`) instead of a
/// generic relay error.
fn authorize(
    send: &mut quinn::SendStream,
    auth: Option<&PeerAuth>,
    model: &str,
) -> Result<(), RelayError> {
    let Some(auth) = auth else {
        return Ok(());
    };
    match auth.policy.evaluate(&auth.peer, model) {
        TrustDecision::Allow => {}
        TrustDecision::Deny(reason) => {
            let _ = send.reset(VarInt::from_u32(RESET_DENIED));
            tracing::warn!(
                peer = %meshgpu_core::trust::hex_encode_32(&auth.peer),
                model = %model,
                reason = %reason,
                "denied relay request",
            );
            return Err(RelayError::Denied(reason));
        }
    }
    if let Some(cap) = auth.policy.rate_limit_for(&auth.peer)
        && !auth.rate_limiter.try_acquire(&auth.peer, cap)
    {
        let _ = send.reset(VarInt::from_u32(RESET_RATE_LIMITED));
        tracing::warn!(
            peer = %meshgpu_core::trust::hex_encode_32(&auth.peer),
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
        };
        let bytes = serde_json::to_vec(&body).unwrap();
        let back: PullRequestBody = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.model, "qwen2.5-coder");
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

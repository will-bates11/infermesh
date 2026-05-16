use crate::prom::record_relay;
use quinn::Connection;
use serde::{Deserialize, Serialize};
use std::time::Instant;
use thiserror::Error;
use tracing::Instrument;

/// The Ollama API call this relay request targets. Centralizing the wire
/// strings here means callers cannot misspell "chat" / "generate" / "embed".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayMethod {
    Chat,
    Generate,
    Embed,
}

impl RelayMethod {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            RelayMethod::Chat => "chat",
            RelayMethod::Generate => "generate",
            RelayMethod::Embed => "embed",
        }
    }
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

/// Handle a relay request from pre-read data using a shared HTTP client.
/// Used when stream type detection has already consumed the data.
pub async fn handle_relay_request_data(
    send: quinn::SendStream,
    data: &[u8],
    ollama_url: &str,
    client: &reqwest::Client,
) -> Result<(), RelayError> {
    let start = Instant::now();
    let newline_pos = data
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| RelayError::Upstream("No header found".into()))?;
    let header: RelayHeader = serde_json::from_slice(&data[..newline_pos])?;
    let method_label = header.method.clone();
    let body = &data[newline_pos + 1..];

    // Enter a span keyed on the originator's request id (if it supplied one)
    // so the responder's relay logs join the same trace as the originator.
    // Peers that predate cross-node tracing omit request_id; we fall back to
    // "local" so the field is always present in structured logs.
    let request_id = header.request_id.as_deref().unwrap_or("local").to_string();
    let span = tracing::info_span!(
        "mesh_relay",
        request_id = %request_id,
        method = %header.method,
        stream = header.stream,
    );

    let result = relay_to_ollama(
        send,
        &header.method,
        header.stream,
        body,
        ollama_url,
        client,
    )
    .instrument(span)
    .await;

    record_relay(&method_label, result.is_ok(), start.elapsed().as_secs_f64());
    result
}

async fn relay_to_ollama(
    mut send: quinn::SendStream,
    method: &str,
    stream: bool,
    body: &[u8],
    ollama_url: &str,
    client: &reqwest::Client,
) -> Result<(), RelayError> {
    let endpoint = match method {
        "chat" => format!("{}/api/chat", ollama_url),
        "generate" => format!("{}/api/generate", ollama_url),
        "embed" => format!("{}/api/embed", ollama_url),
        other => return Err(RelayError::Upstream(format!("Unknown method: {other}"))),
    };

    tracing::debug!(method = %method, stream = stream, "relaying request to ollama");

    let resp = client
        .post(&endpoint)
        .header("Content-Type", "application/json")
        .body(body.to_vec())
        .send()
        .await
        .map_err(|e| RelayError::Upstream(e.to_string()))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(RelayError::Upstream(format!("{status}: {text}")));
    }

    use tokio_stream::StreamExt;
    let byte_stream = resp.bytes_stream();
    tokio::pin!(byte_stream);

    while let Some(chunk) = byte_stream.next().await {
        let bytes = chunk.map_err(|e| RelayError::Upstream(e.to_string()))?;
        send.write_all(&bytes).await?;
    }
    send.finish()?;

    Ok(())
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

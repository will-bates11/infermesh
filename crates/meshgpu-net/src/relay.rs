use quinn::Connection;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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

/// Header sent at the start of a relay stream to identify the request type.
#[derive(Debug, Serialize, Deserialize)]
pub struct RelayHeader {
    /// "chat" or "generate"
    pub method: String,
    /// Whether to stream the response
    pub stream: bool,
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

    // Send header line
    let mut header_bytes = serde_json::to_vec(header)?;
    header_bytes.push(b'\n');
    send.write_all(&header_bytes).await?;

    // Send request body
    send.write_all(body).await?;
    send.finish()?;

    Ok(recv)
}

/// Handle an incoming relay request from a peer.
/// Reads the header and body, forwards to local Ollama, streams response back.
pub async fn handle_relay_request(
    send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    ollama_url: &str,
) -> Result<(), RelayError> {
    let data = recv.read_to_end(32 * 1024 * 1024).await?;
    handle_relay_request_data(send, &data, ollama_url).await
}

/// Handle a relay request from pre-read data.
/// Used when stream type detection has already consumed the data.
pub async fn handle_relay_request_data(
    mut send: quinn::SendStream,
    data: &[u8],
    ollama_url: &str,
) -> Result<(), RelayError> {
    // Split header (first line) from body
    let newline_pos = data
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| RelayError::Upstream("No header found".into()))?;
    let header: RelayHeader = serde_json::from_slice(&data[..newline_pos])?;
    let body = &data[newline_pos + 1..];

    let endpoint = match header.method.as_str() {
        "chat" => format!("{}/api/chat", ollama_url),
        "generate" => format!("{}/api/generate", ollama_url),
        other => return Err(RelayError::Upstream(format!("Unknown method: {other}"))),
    };

    let client = reqwest::Client::new();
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

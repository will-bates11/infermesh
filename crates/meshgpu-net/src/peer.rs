use meshgpu_core::capability::{CapabilityMessage, PROTOCOL_VERSION};
use quinn::Connection;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum PeerError {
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
    #[error("Stream closed unexpectedly")]
    StreamClosed,
}

/// Exchange capabilities with a peer over a QUIC connection.
/// Opens a bidirectional stream, sends our capabilities, reads theirs.
pub async fn exchange_capabilities(
    conn: &Connection,
    our_capabilities: &CapabilityMessage,
) -> Result<CapabilityMessage, PeerError> {
    let (mut send, mut recv) = conn.open_bi().await?;

    // Send our capabilities as a JSON line
    let mut msg = serde_json::to_vec(our_capabilities)?;
    msg.push(b'\n');
    send.write_all(&msg).await?;
    send.finish()?;

    // Read peer's capabilities
    let data = recv.read_to_end(64 * 1024).await?;
    let peer_caps: CapabilityMessage = serde_json::from_slice(&data)?;

    if peer_caps.version != PROTOCOL_VERSION {
        tracing::warn!(
            "Peer '{}' uses protocol version {} (we use {}); connected anyway",
            peer_caps.node_name,
            peer_caps.version,
            PROTOCOL_VERSION
        );
    }

    Ok(peer_caps)
}

/// Handle incoming capability exchange (responder side).
/// Reads peer's capabilities from an accepted stream, sends ours back.
pub async fn handle_capability_exchange(
    send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    our_capabilities: &CapabilityMessage,
) -> Result<CapabilityMessage, PeerError> {
    let data = recv.read_to_end(64 * 1024).await?;
    handle_capability_exchange_data(send, &data, our_capabilities).await
}

/// Handle capability exchange from pre-read data.
/// Used when stream type detection has already consumed the data.
pub async fn handle_capability_exchange_data(
    mut send: quinn::SendStream,
    data: &[u8],
    our_capabilities: &CapabilityMessage,
) -> Result<CapabilityMessage, PeerError> {
    let peer_caps: CapabilityMessage = serde_json::from_slice(data)?;

    if peer_caps.version != PROTOCOL_VERSION {
        tracing::warn!(
            "Peer '{}' uses protocol version {} (we use {}); connected anyway",
            peer_caps.node_name,
            peer_caps.version,
            PROTOCOL_VERSION
        );
    }

    // Send ours back
    let mut msg = serde_json::to_vec(our_capabilities)?;
    msg.push(b'\n');
    send.write_all(&msg).await?;
    send.finish()?;

    Ok(peer_caps)
}

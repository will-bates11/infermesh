use infermesh_core::capability::{CapabilityMessage, PROTOCOL_VERSION};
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

/// Sanitize a peer-supplied name for safe use in logs and display.
/// Strips control characters (including ANSI escape sequences) and limits
/// the name to 64 characters so untrusted peer data cannot corrupt logs.
pub fn sanitize_peer_name(name: &str) -> String {
    let s: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    if s.trim().is_empty() {
        "unknown".to_string()
    } else {
        s
    }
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
    let mut peer_caps: CapabilityMessage = serde_json::from_slice(&data)?;

    peer_caps.node_name = sanitize_peer_name(&peer_caps.node_name);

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
    let mut peer_caps: CapabilityMessage = serde_json::from_slice(data)?;

    peer_caps.node_name = sanitize_peer_name(&peer_caps.node_name);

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_control_chars() {
        // ESC (\x1b) is a control char and is stripped; printable chars like [31m remain
        assert_eq!(sanitize_peer_name("hello\x1b[31mworld"), "hello[31mworld");
        assert_eq!(sanitize_peer_name("node\n1"), "node1");
        assert_eq!(sanitize_peer_name("node\r\n"), "node");
    }

    #[test]
    fn sanitize_truncates_at_64_chars() {
        let long = "a".repeat(100);
        assert_eq!(sanitize_peer_name(&long).len(), 64);
    }

    #[test]
    fn sanitize_empty_or_whitespace_returns_unknown() {
        assert_eq!(sanitize_peer_name(""), "unknown");
        assert_eq!(sanitize_peer_name("   "), "unknown");
    }

    #[test]
    fn sanitize_normal_name_unchanged() {
        assert_eq!(sanitize_peer_name("my-gpu-box"), "my-gpu-box");
    }
}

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
/// Clean up the neighbor list a peer advertised before anything stores or
/// prints it. The list is the peer's claim, not something we verified: an
/// entry whose key is not a 32-byte hex key is dropped, since the key is the
/// address and a malformed one can only mislead; names get the same treatment
/// as the peer's own name; and the list is capped so a peer cannot make us
/// hold an arbitrarily long one.
pub fn sanitize_neighbors(neighbors: &mut Vec<infermesh_core::capability::NeighborNode>) {
    neighbors.truncate(infermesh_core::capability::MAX_ADVERTISED_NEIGHBORS);
    neighbors.retain_mut(|n| match infermesh_core::trust::hex_decode_32(&n.key) {
        Some(key) => {
            n.key = infermesh_core::trust::hex_encode_32(&key);
            n.name = sanitize_peer_name(&n.name);
            true
        }
        None => false,
    });
}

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
    sanitize_neighbors(&mut peer_caps.neighbors);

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
    sanitize_neighbors(&mut peer_caps.neighbors);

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
    fn advertised_neighbors_are_cleaned_before_use() {
        use infermesh_core::capability::{MAX_ADVERTISED_NEIGHBORS, NeighborNode};
        let good = "AB".repeat(32);
        let mut neighbors = vec![
            NeighborNode {
                key: good.clone(),
                name: "spoke\x1b[31m\n".to_string(),
            },
            NeighborNode {
                key: "not-a-key".to_string(),
                name: "bogus".to_string(),
            },
        ];
        sanitize_neighbors(&mut neighbors);
        assert_eq!(neighbors.len(), 1, "a malformed key is dropped");
        assert_eq!(neighbors[0].key, good.to_lowercase());
        assert_eq!(neighbors[0].name, "spoke[31m");

        let mut flood: Vec<NeighborNode> = (0..MAX_ADVERTISED_NEIGHBORS + 50)
            .map(|i| NeighborNode {
                key: format!("{i:064x}"),
                name: format!("n{i}"),
            })
            .collect();
        sanitize_neighbors(&mut flood);
        assert_eq!(flood.len(), MAX_ADVERTISED_NEIGHBORS);
    }

    #[test]
    fn sanitize_normal_name_unchanged() {
        assert_eq!(sanitize_peer_name("my-gpu-box"), "my-gpu-box");
    }
}

use crate::capability::CapabilityMessage;
use std::net::SocketAddr;

/// Information about a connected peer.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub node_name: String,
    pub addr: SocketAddr,
    pub public_key: [u8; 32],
    pub capabilities: Option<CapabilityMessage>,
}

/// Status of a peer connection.
#[derive(Debug, Clone, PartialEq)]
pub enum PeerStatus {
    Connecting,
    Connected,
    Disconnected,
}

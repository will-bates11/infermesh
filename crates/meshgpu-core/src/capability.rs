use serde::{Deserialize, Serialize};

/// A model available on a node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCapability {
    pub name: String,
    pub parameter_size: Option<String>,
    pub quantization: Option<String>,
}

/// A node's capability advertisement sent to peers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityMessage {
    pub node_name: String,
    pub models: Vec<ModelCapability>,
    pub accepting_requests: bool,
}

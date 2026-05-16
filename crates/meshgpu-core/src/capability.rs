use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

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
    /// Wire-level discriminator. Always "capability" on new senders so a
    /// receiver can dispatch without relying on structural cues. Defaults to
    /// "capability" on deserialization for legacy peers that omit it.
    #[serde(default = "default_capability_kind")]
    pub kind: String,
    pub node_name: String,
    pub models: Vec<ModelCapability>,
    pub accepting_requests: bool,
    /// Protocol version. Peers on different versions still connect; a warning
    /// is logged when versions differ.
    #[serde(default = "default_version")]
    pub version: u32,
    /// Port this node is listening on for mesh connections. Set on outbound
    /// capability messages so the receiver can store a reconnectable address
    /// instead of the ephemeral remote socket port. None for legacy peers.
    #[serde(default)]
    pub listen_port: Option<u16>,
}

fn default_capability_kind() -> String {
    "capability".to_string()
}

fn default_version() -> u32 {
    PROTOCOL_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_roundtrip() {
        let msg = CapabilityMessage {
            kind: "capability".to_string(),
            node_name: "alice".to_string(),
            models: vec![ModelCapability {
                name: "llama3:8b".to_string(),
                parameter_size: Some("8B".to_string()),
                quantization: Some("Q4_K_M".to_string()),
            }],
            accepting_requests: true,
            version: PROTOCOL_VERSION,
            listen_port: Some(9990),
        };
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: CapabilityMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.kind, "capability");
        assert_eq!(decoded.node_name, "alice");
        assert_eq!(decoded.models.len(), 1);
        assert_eq!(decoded.models[0].name, "llama3:8b");
        assert!(decoded.accepting_requests);
        assert_eq!(decoded.version, PROTOCOL_VERSION);
        assert_eq!(decoded.listen_port, Some(9990));
    }

    #[test]
    fn not_accepting_empty_models() {
        let msg = CapabilityMessage {
            kind: "capability".to_string(),
            node_name: "bob".to_string(),
            models: vec![],
            accepting_requests: false,
            version: PROTOCOL_VERSION,
            listen_port: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let decoded: CapabilityMessage = serde_json::from_str(&json).unwrap();
        assert!(!decoded.accepting_requests);
        assert!(decoded.models.is_empty());
    }

    #[test]
    fn old_peer_without_version_defaults_to_one() {
        let json = r#"{"node_name":"legacy","models":[],"accepting_requests":true}"#;
        let decoded: CapabilityMessage = serde_json::from_str(json).unwrap();
        assert_eq!(decoded.version, 1);
        assert!(decoded.listen_port.is_none());
        // Legacy peer omits kind: defaults to "capability".
        assert_eq!(decoded.kind, "capability");
    }

    #[test]
    fn optional_fields_none() {
        let model = ModelCapability {
            name: "phi3".to_string(),
            parameter_size: None,
            quantization: None,
        };
        let json = serde_json::to_string(&model).unwrap();
        let decoded: ModelCapability = serde_json::from_str(&json).unwrap();
        assert!(decoded.parameter_size.is_none());
        assert!(decoded.quantization.is_none());
    }

    #[test]
    fn oversized_capability_message_truncation_fails() {
        let models: Vec<ModelCapability> = (0..10_000)
            .map(|i| ModelCapability {
                name: format!("model-{i:06}"),
                parameter_size: Some("7B".to_string()),
                quantization: Some("Q4_K_M".to_string()),
            })
            .collect();
        let msg = CapabilityMessage {
            kind: "capability".to_string(),
            node_name: "spammer".to_string(),
            models,
            accepting_requests: true,
            version: PROTOCOL_VERSION,
            listen_port: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.len() > 64 * 1024, "expected oversized message");
        let truncated = &json[..64 * 1024];
        let result: Result<CapabilityMessage, _> = serde_json::from_str(truncated);
        assert!(result.is_err(), "truncated JSON must fail to parse");
    }
}

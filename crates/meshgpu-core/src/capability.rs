use serde::{Deserialize, Serialize};

use crate::ollama_types::OllamaModel;

pub const PROTOCOL_VERSION: u32 = 1;

/// A model available on a node.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCapability {
    pub name: String,
    pub parameter_size: Option<String>,
    pub quantization: Option<String>,
    /// Model family (e.g. "llama", "qwen2", "llava"). From the backend's
    /// model metadata. `#[serde(default)]` so a peer on an older protocol
    /// (which omits it) still deserializes.
    #[serde(default)]
    pub family: Option<String>,
    /// Structured capabilities this model supports, e.g. `["vision"]`. Used to
    /// route requests by requirement (a request carrying an image prefers a
    /// vision-capable peer) rather than by model name alone. Empty for a model
    /// with no recognized special capabilities, or a peer on an older protocol.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Maximum context window (tokens) the model supports, when the backend
    /// reports it (Ollama via `/api/show`). `None` when unknown or the backend
    /// does not expose it. `#[serde(default)]` so an older peer that omits it
    /// still deserializes.
    #[serde(default)]
    pub context_length: Option<u32>,
}

impl ModelCapability {
    /// Build a capability entry from a backend model listing, inferring the
    /// structured `capabilities` from the model name and family.
    pub fn from_ollama_model(m: &OllamaModel) -> Self {
        let family = m.details.as_ref().and_then(|d| d.family.clone());
        let capabilities = infer_capabilities(&m.name, family.as_deref());
        Self {
            name: m.name.clone(),
            parameter_size: m.details.as_ref().and_then(|d| d.parameter_size.clone()),
            quantization: m
                .details
                .as_ref()
                .and_then(|d| d.quantization_level.clone()),
            family,
            capabilities,
            // /api/tags does not report context length; it is filled in
            // separately via /api/show (see Backend::context_length).
            context_length: None,
        }
    }

    /// True when this model advertises every capability in `required`.
    pub fn has_capabilities(&self, required: &[&str]) -> bool {
        required
            .iter()
            .all(|req| self.capabilities.iter().any(|c| c == req))
    }
}

/// Capability marker for a model that accepts image input.
pub const CAP_VISION: &str = "vision";

/// Infer a model's structured capabilities from its name and family.
///
/// Backends like Ollama's `/api/tags` do not report modality directly, so we
/// recognize the well-known vision model families by name. This is a
/// best-effort heuristic (a curated substring match), not an authoritative
/// probe; an unrecognized vision model simply routes by name as before.
pub fn infer_capabilities(name: &str, family: Option<&str>) -> Vec<String> {
    // Substrings that mark a vision-capable model. Kept conservative to avoid
    // false positives; extend as new multimodal families appear.
    const VISION_MARKERS: [&str; 7] = [
        "llava",
        "vision",
        "moondream",
        "bakllava",
        "-vl", // qwen2-vl, qwen2.5-vl, ...
        "minicpm-v",
        "pixtral",
    ];
    let haystack = format!("{name} {}", family.unwrap_or("")).to_lowercase();
    let mut caps = Vec::new();
    if VISION_MARKERS.iter().any(|m| haystack.contains(m)) {
        caps.push(CAP_VISION.to_string());
    }
    caps
}

/// A model a node can reach through a peer rather than serve itself.
///
/// This is what lets two spokes of a hub-and-spoke mesh use each other: the
/// hub advertises each spoke's models as reachable, so the other spoke can see
/// them and route through the hub instead of being cut off.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReachableModel {
    pub name: String,
    /// Display name of the next hop toward the model. Diagnostic only; routing
    /// forwards to whichever connected peer advertised it.
    pub via: String,
    /// Distance from the advertising node. 1 means "a peer of mine serves it".
    pub hops: u8,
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
    /// Models this node cannot serve itself but can reach through its own
    /// peers. Empty for a peer that predates multi-hop routing, which simply
    /// means nothing extra is reachable through it.
    #[serde(default)]
    pub reachable: Vec<ReachableModel>,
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
                ..Default::default()
            }],
            accepting_requests: true,
            version: PROTOCOL_VERSION,
            listen_port: Some(9990),
            reachable: Vec::new(),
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
            reachable: Vec::new(),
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
            ..Default::default()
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
                ..Default::default()
            })
            .collect();
        let msg = CapabilityMessage {
            kind: "capability".to_string(),
            node_name: "spammer".to_string(),
            models,
            accepting_requests: true,
            version: PROTOCOL_VERSION,
            listen_port: None,
            reachable: Vec::new(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.len() > 64 * 1024, "expected oversized message");
        let truncated = &json[..64 * 1024];
        let result: Result<CapabilityMessage, _> = serde_json::from_str(truncated);
        assert!(result.is_err(), "truncated JSON must fail to parse");
    }

    #[test]
    fn infer_capabilities_flags_known_vision_models() {
        for name in [
            "llava:7b",
            "llama3.2-vision",
            "qwen2-vl",
            "moondream",
            "pixtral",
        ] {
            assert_eq!(
                infer_capabilities(name, None),
                vec![CAP_VISION.to_string()],
                "{name} should be flagged vision"
            );
        }
    }

    #[test]
    fn infer_capabilities_empty_for_text_models() {
        for name in ["llama3:8b", "qwen2:7b", "phi3", "mistral"] {
            assert!(
                infer_capabilities(name, Some("llama")).is_empty(),
                "{name} should have no special capabilities"
            );
        }
    }

    #[test]
    fn has_capabilities_matches_required_set() {
        let vision = ModelCapability {
            name: "llava".to_string(),
            capabilities: vec![CAP_VISION.to_string()],
            ..Default::default()
        };
        let text = ModelCapability {
            name: "llama3".to_string(),
            ..Default::default()
        };
        assert!(vision.has_capabilities(&[CAP_VISION]));
        assert!(vision.has_capabilities(&[])); // no requirement always matches
        assert!(!text.has_capabilities(&[CAP_VISION]));
        assert!(text.has_capabilities(&[]));
    }

    #[test]
    fn from_ollama_model_carries_metadata_and_infers_vision() {
        use crate::ollama_types::{OllamaModel, OllamaModelDetails};
        let m = OllamaModel {
            name: "llava:13b".to_string(),
            model: None,
            modified_at: None,
            size: None,
            details: Some(OllamaModelDetails {
                family: Some("llava".to_string()),
                parameter_size: Some("13B".to_string()),
                quantization_level: Some("Q4_0".to_string()),
            }),
        };
        let cap = ModelCapability::from_ollama_model(&m);
        assert_eq!(cap.name, "llava:13b");
        assert_eq!(cap.parameter_size.as_deref(), Some("13B"));
        assert_eq!(cap.quantization.as_deref(), Some("Q4_0"));
        assert_eq!(cap.family.as_deref(), Some("llava"));
        assert_eq!(cap.capabilities, vec![CAP_VISION.to_string()]);
        // /api/tags carries no context length; it is filled in later.
        assert_eq!(cap.context_length, None);
    }

    #[test]
    fn context_length_survives_capability_serde() {
        let model = ModelCapability {
            name: "llama3:8b".to_string(),
            context_length: Some(8192),
            ..Default::default()
        };
        let json = serde_json::to_string(&model).unwrap();
        let decoded: ModelCapability = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.context_length, Some(8192));

        // A peer on an older protocol omits the field: defaults to None.
        let legacy = r#"{"name":"llama3:8b","parameter_size":null,"quantization":null}"#;
        let decoded: ModelCapability = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.context_length, None);
    }
}

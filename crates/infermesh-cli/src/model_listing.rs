//! What `infermesh models` reports, and where it came from.
//!
//! The command used to talk only to the local inference backend while
//! describing itself as showing "local + mesh". On a working mesh it printed a
//! strict subset of the usable models with nothing to indicate the omission,
//! and `--json` handed a script the same confidently short answer. Pooling
//! models across machines is the point of the product, so "which models can I
//! use" needs to be answered by the component that knows: the daemon.
//!
//! This type is the shape of the answer, carrying which source produced it so
//! neither a reader nor a script has to guess whether the mesh half is empty
//! or simply absent.

use anyhow::{Context, Result};
use infermesh_core::ollama_types::OllamaTagsResponse;

/// A model served by this node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalModel {
    pub name: String,
    /// Detail fields are populated only when the answer came from a backend
    /// that reports them. The daemon's status endpoint carries model names
    /// alone, so these are `None` on the daemon path.
    pub parameter_size: Option<String>,
    pub quantization: Option<String>,
    pub size: Option<u64>,
    pub modified_at: Option<String>,
}

impl LocalModel {
    fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            parameter_size: None,
            quantization: None,
            size: None,
            modified_at: None,
        }
    }

    /// " (7B, Q4_0)" when the source knew, empty when it did not.
    fn detail_suffix(&self) -> String {
        match (&self.parameter_size, &self.quantization) {
            (None, None) => String::new(),
            (p, q) => format!(
                " ({}, {})",
                p.as_deref().unwrap_or("?"),
                q.as_deref().unwrap_or("?")
            ),
        }
    }
}

/// A model reachable through a peer rather than served here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshModel {
    pub name: String,
    /// The peer a request for this model would be sent to. `None` when the
    /// daemon withheld it: an inference-scoped API key is told which models
    /// exist, not which node serves them.
    pub peer: Option<String>,
}

/// Which component answered, since that determines what the answer can cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A running daemon, which sees both halves.
    Daemon { url: String, node_name: String },
    /// The inference backend directly, which only ever sees this machine.
    Backend { url: String },
}

impl Source {
    fn tag(&self) -> &'static str {
        match self {
            Source::Daemon { .. } => "daemon",
            Source::Backend { .. } => "backend",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelListing {
    pub source: Source,
    pub local: Vec<LocalModel>,
    /// `None` means the source cannot see the mesh at all, which is a
    /// different answer from a mesh that is reachable and has no models on it.
    pub mesh: Option<Vec<MeshModel>>,
}

impl ModelListing {
    /// Read a daemon's `/v1/status` body. Missing or oddly-typed fields are
    /// treated as empty rather than fatal: an old daemon on the other end
    /// should degrade to a shorter answer, not to a parse error.
    pub fn from_status(status: &serde_json::Value, url: &str) -> Self {
        let node_name = status
            .get("node_name")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        let local = status
            .get("local_models")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(LocalModel::named)
                    .collect()
            })
            .unwrap_or_default();

        let mesh = status
            .get("mesh_models")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|entry| {
                        Some(MeshModel {
                            name: entry.get("model")?.as_str()?.to_string(),
                            peer: entry
                                .get("peer")
                                .and_then(|p| p.as_str())
                                .map(str::to_string),
                        })
                    })
                    .collect()
            });

        Self {
            source: Source::Daemon {
                url: url.to_string(),
                node_name,
            },
            local,
            mesh,
        }
    }

    pub fn from_backend(tags: &OllamaTagsResponse, url: &str) -> Self {
        Self {
            source: Source::Backend {
                url: url.to_string(),
            },
            local: tags
                .models
                .iter()
                .map(|m| LocalModel {
                    name: m.name.clone(),
                    parameter_size: m.details.as_ref().and_then(|d| d.parameter_size.clone()),
                    quantization: m
                        .details
                        .as_ref()
                        .and_then(|d| d.quantization_level.clone()),
                    size: m.size,
                    modified_at: m.modified_at.clone(),
                })
                .collect(),
            mesh: None,
        }
    }

    /// Fill in parameter size and quantization from a backend listing for the
    /// models that appear in both. The daemon reports names only, and losing
    /// the detail that the old local-only output printed would be a step back
    /// for the single-node case. Only safe when the daemon and the backend
    /// describe the same machine; the caller checks that.
    pub fn enrich_from_backend(&mut self, tags: &OllamaTagsResponse) {
        for model in &mut self.local {
            let Some(m) = tags.models.iter().find(|m| m.name == model.name) else {
                continue;
            };
            model.parameter_size = m.details.as_ref().and_then(|d| d.parameter_size.clone());
            model.quantization = m
                .details
                .as_ref()
                .and_then(|d| d.quantization_level.clone());
            model.size = m.size;
            model.modified_at = m.modified_at.clone();
        }
    }

    pub fn to_json(&self) -> Result<String> {
        let local: Vec<_> = self
            .local
            .iter()
            .map(|m| {
                serde_json::json!({
                    "name": m.name,
                    "parameter_size": m.parameter_size,
                    "quantization": m.quantization,
                    "size": m.size,
                    "modified_at": m.modified_at,
                })
            })
            .collect();

        let mesh = match &self.mesh {
            // Explicitly null, not omitted: a consumer must be able to tell
            // "this source cannot see the mesh" from "the mesh has nothing".
            None => serde_json::Value::Null,
            Some(entries) => serde_json::Value::Array(
                entries
                    .iter()
                    .map(|m| serde_json::json!({ "name": m.name, "peer": m.peer }))
                    .collect(),
            ),
        };

        let mut body = serde_json::json!({
            "source": self.source.tag(),
            "local": local,
            "mesh": mesh,
            // Kept as an alias of `local` so consumers written against the
            // original local-only shape keep working.
            "models": local,
        });
        if let Source::Daemon { url, node_name } = &self.source {
            body["node_name"] = serde_json::json!(node_name);
            body["daemon_url"] = serde_json::json!(url);
        }
        serde_json::to_string_pretty(&body).context("failed to serialize models")
    }

    pub fn print(&self) {
        match &self.source {
            Source::Daemon { node_name, .. } => println!("Local models ({node_name}):"),
            Source::Backend { .. } => println!("Local models:"),
        }
        if self.local.is_empty() {
            println!("  (none) Pull one with: ollama pull <model>");
        } else {
            for m in &self.local {
                println!("  {}{}", m.name, m.detail_suffix());
            }
        }

        match &self.mesh {
            None => {
                println!();
                println!(
                    "Mesh models: not available. This listing came from the inference \
                     backend, which only knows this machine."
                );
            }
            Some(entries) if entries.is_empty() => {
                println!();
                println!("Mesh models:");
                println!("  (none reachable)");
            }
            Some(entries) => {
                println!();
                println!("Mesh models:");
                for m in entries {
                    match &m.peer {
                        Some(peer) => println!("  {} (from {peer})", m.name),
                        None => println!("  {}", m.name),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_json() -> serde_json::Value {
        serde_json::json!({
            "node_name": "node-a",
            "local_models": ["alpha"],
            "mesh_models": [
                { "model": "beta", "peer": "node-b" },
                { "model": "gamma", "peer": "node-c" },
            ],
        })
    }

    fn tags(models: &[(&str, Option<&str>)]) -> OllamaTagsResponse {
        let body = serde_json::json!({
            "models": models.iter().map(|(name, param)| serde_json::json!({
                "name": name,
                "size": 42,
                "details": param.map(|p| serde_json::json!({
                    "parameter_size": p,
                    "quantization_level": "Q4_0",
                })),
            })).collect::<Vec<_>>(),
        });
        serde_json::from_value(body).expect("tags fixture parses")
    }

    #[test]
    fn mesh_model_without_a_peer_is_kept() {
        // An inference-scoped key is told which mesh models exist but not
        // which node serves them. The model must still be listed.
        let status = serde_json::json!({
            "local_models": [],
            "mesh_models": [{ "model": "beta" }],
        });
        let listing = ModelListing::from_status(&status, "http://127.0.0.1:8080");
        let mesh = listing.mesh.expect("mesh_models was present");
        assert_eq!(mesh.len(), 1);
        assert_eq!(mesh[0].name, "beta");
        assert_eq!(mesh[0].peer, None);
    }

    #[test]
    fn the_daemon_answer_carries_both_halves() {
        let listing = ModelListing::from_status(&status_json(), "http://127.0.0.1:8080");
        assert_eq!(
            listing
                .local
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha"]
        );
        let mesh = listing.mesh.expect("a daemon can see the mesh");
        assert_eq!(
            mesh.iter()
                .map(|m| (m.name.as_str(), m.peer.as_deref().unwrap_or("")))
                .collect::<Vec<_>>(),
            [("beta", "node-b"), ("gamma", "node-c")]
        );
    }

    #[test]
    fn the_backend_answer_says_it_cannot_see_the_mesh() {
        let listing = ModelListing::from_backend(&tags(&[("alpha", Some("7B"))]), "http://x:11434");
        assert!(
            listing.mesh.is_none(),
            "a backend listing must not claim an empty mesh"
        );
        let json: serde_json::Value =
            serde_json::from_str(&listing.to_json().expect("serialize")).expect("parse");
        assert_eq!(json["source"], "backend");
        assert!(
            json["mesh"].is_null(),
            "mesh must be null, not [], when the source cannot see it"
        );
    }

    #[test]
    fn an_empty_mesh_is_distinguishable_from_an_unseen_one() {
        let status = serde_json::json!({
            "node_name": "node-a",
            "local_models": ["alpha"],
            "mesh_models": [],
        });
        let listing = ModelListing::from_status(&status, "http://127.0.0.1:8080");
        let json: serde_json::Value =
            serde_json::from_str(&listing.to_json().expect("serialize")).expect("parse");
        assert!(json["mesh"].is_array(), "an answered-but-empty mesh is []");
        assert_eq!(json["mesh"].as_array().expect("array").len(), 0);
        assert_eq!(json["source"], "daemon");
        assert_eq!(json["node_name"], "node-a");
    }

    #[test]
    fn the_original_models_field_still_holds_the_local_list() {
        let listing = ModelListing::from_backend(&tags(&[("alpha", Some("7B"))]), "http://x:11434");
        let json: serde_json::Value =
            serde_json::from_str(&listing.to_json().expect("serialize")).expect("parse");
        assert_eq!(json["models"], json["local"]);
        assert_eq!(json["models"][0]["name"], "alpha");
        assert_eq!(json["models"][0]["parameter_size"], "7B");
    }

    #[test]
    fn enrichment_fills_detail_the_daemon_does_not_report() {
        let mut listing = ModelListing::from_status(&status_json(), "http://127.0.0.1:8080");
        assert_eq!(listing.local[0].parameter_size, None);

        listing.enrich_from_backend(&tags(&[("alpha", Some("7B")), ("unrelated", Some("70B"))]));
        assert_eq!(listing.local[0].parameter_size.as_deref(), Some("7B"));
        assert_eq!(listing.local[0].quantization.as_deref(), Some("Q4_0"));
        assert_eq!(
            listing.local.len(),
            1,
            "enrichment must not add models the daemon did not report"
        );
    }

    #[test]
    fn enrichment_leaves_a_model_the_backend_does_not_have() {
        let mut listing = ModelListing::from_status(&status_json(), "http://127.0.0.1:8080");
        listing.enrich_from_backend(&tags(&[("something-else", Some("7B"))]));
        assert_eq!(listing.local[0].parameter_size, None);
    }

    #[test]
    fn a_status_body_missing_its_fields_degrades_rather_than_failing() {
        let listing = ModelListing::from_status(&serde_json::json!({}), "http://127.0.0.1:8080");
        assert!(listing.local.is_empty());
        assert!(
            listing.mesh.is_none(),
            "a body with no mesh_models has not told us the mesh is empty"
        );
        match listing.source {
            Source::Daemon { node_name, .. } => assert_eq!(node_name, "unknown"),
            Source::Backend { .. } => panic!("source should still be the daemon"),
        }
    }

    #[test]
    fn detail_is_omitted_rather_than_printed_as_unknown() {
        assert_eq!(LocalModel::named("alpha").detail_suffix(), "");
        let partial = LocalModel {
            parameter_size: Some("7B".into()),
            ..LocalModel::named("alpha")
        };
        assert_eq!(partial.detail_suffix(), " (7B, ?)");
    }
}

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use infermesh_net::metrics::MetricsSnapshot;
use serde::Serialize;

use crate::auth::CallerId;
use crate::proxy::AppState;

#[derive(Serialize)]
pub struct StatusResponse {
    pub node_name: String,
    /// Scope of the key this response was served to: always `"admin"` here,
    /// since an inference key gets [`InferenceStatusResponse`] instead. Lets a
    /// client decide what to offer without probing for a 403.
    pub scope: &'static str,
    pub mesh_active: bool,
    pub peer_count: usize,
    /// Requests this node has routed to a peer since the daemon started,
    /// successful or not. A process-lifetime counter: it does not fall when a
    /// peer disconnects or reconnects, unlike the per-peer `metrics`, which
    /// describe the current connection only.
    pub total_mesh_requests: u64,
    pub peers: Vec<PeerStatusEntry>,
    pub local_models: Vec<String>,
    pub mesh_models: Vec<MeshModelEntry>,
    /// Recent mesh routing decisions (newest first): which peer served which
    /// model, at what score, and whether it succeeded.
    pub recent_routes: Vec<infermesh_net::routing_log::RouteRecord>,
    /// Per-API-key usage (name, optional per-minute quota, admitted request
    /// count). Empty and omitted when the proxy is unauthenticated.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub auth_keys: Vec<crate::auth::KeyUsage>,
}

#[derive(Serialize)]
pub struct PeerStatusEntry {
    pub node_name: String,
    pub addr: String,
    /// First 8 bytes of the peer's public key, base58. The handle used to
    /// address the peer for removal (`DELETE /v1/peers/{fingerprint}`).
    pub fingerprint: String,
    pub model_count: usize,
    pub routing_score: u64,
    pub metrics: MetricsSnapshot,
    /// Whether the peer reports an accelerator. Null when it cannot say: an
    /// older peer, a backend with no such notion, or a node with nothing
    /// currently loaded. Null is not "no GPU".
    pub accelerator: Option<bool>,
    /// Models the peer currently holds in memory, so a request for one of them
    /// starts generating instead of waiting on a load. Empty when the peer
    /// reports no residency at all.
    pub loaded_models: Vec<String>,
    /// False once the connection to the peer has closed. The peer stays
    /// listed until the health monitor has tried to reconnect, but nothing is
    /// routed to it and none of its models are offered.
    pub connected: bool,
    /// False while the peer is shutting down, or when its trust policy allows
    /// this node nothing. Not routed to in either case.
    pub accepting_requests: bool,
    /// Nodes one hop past this peer, as the peer reported them. Unverified:
    /// the list and the names in it are the peer's claim. Topology, so it is
    /// part of the admin view only.
    pub neighbors: Vec<NeighborEntry>,
}

#[derive(Serialize)]
pub struct NeighborEntry {
    pub node_name: String,
    pub fingerprint: String,
    pub public_key: String,
}

#[derive(Serialize)]
pub struct MeshModelEntry {
    pub model: String,
    pub peer: String,
}

/// What an inference-scoped key is shown: enough to pick a model and tell
/// whether the mesh is up, and nothing about who else is in it.
///
/// This is its own type on purpose. Serializing [`StatusResponse`] and
/// removing fields would mean a field added there later reaches inference
/// keys unless someone remembers to strip it. Here a new field is withheld
/// until it is deliberately added.
#[derive(Serialize)]
pub struct InferenceStatusResponse {
    pub node_name: String,
    pub scope: &'static str,
    pub mesh_active: bool,
    pub local_models: Vec<String>,
    pub mesh_models: Vec<InferenceMeshModelEntry>,
}

/// A mesh model as an inference key sees it: the name only. Which peer serves
/// it is topology.
#[derive(Serialize)]
pub struct InferenceMeshModelEntry {
    pub model: String,
}

pub async fn status(
    State(state): State<AppState>,
    Extension(caller): Extension<CallerId>,
) -> Response {
    let local_models = match state.backend.list_models().await {
        Ok(tags) => tags.models.iter().map(|m| m.name.clone()).collect(),
        Err(_) => Vec::new(),
    };

    if !state.auth.is_admin(caller) {
        let mesh_models = match &state.mesh {
            Some(mesh) => mesh
                .all_mesh_models()
                .await
                .into_iter()
                .map(|(model, _peer)| InferenceMeshModelEntry { model })
                .collect(),
            None => Vec::new(),
        };
        return Json(InferenceStatusResponse {
            node_name: state.node_name,
            scope: infermesh_core::config::KeyScope::Inference.as_str(),
            mesh_active: state.mesh.is_some(),
            local_models,
            mesh_models,
        })
        .into_response();
    }

    let (mesh_active, peer_count, peers, mesh_models, total_mesh_requests) =
        if let Some(mesh) = &state.mesh {
            let connected = mesh.connected_peers().await;
            let peer_count = connected.len();
            let total_mesh_requests = mesh.total_routed();
            let peers: Vec<PeerStatusEntry> = connected
                .iter()
                .map(|p| PeerStatusEntry {
                    node_name: p.node_name.clone(),
                    addr: p.addr.to_string(),
                    fingerprint: p.fingerprint.clone(),
                    model_count: p.models.len(),
                    routing_score: p.routing_score,
                    metrics: p.metrics.clone(),
                    accelerator: p.accelerator,
                    loaded_models: p.loaded_models.clone(),
                    connected: p.connected,
                    accepting_requests: p.accepting_requests,
                    neighbors: p
                        .neighbors
                        .iter()
                        .map(|n| NeighborEntry {
                            node_name: n.node_name.clone(),
                            fingerprint: n.fingerprint.clone(),
                            public_key: n.public_key.clone(),
                        })
                        .collect(),
                })
                .collect();

            let mesh_models: Vec<MeshModelEntry> = mesh
                .all_mesh_models()
                .await
                .into_iter()
                .map(|(model, peer)| MeshModelEntry { model, peer })
                .collect();

            (true, peer_count, peers, mesh_models, total_mesh_requests)
        } else {
            (false, 0, Vec::new(), Vec::new(), 0)
        };

    let recent_routes = state
        .mesh
        .as_ref()
        .map(|m| m.recent_routes())
        .unwrap_or_default();

    let auth_keys = state.auth.key_usage();

    Json(StatusResponse {
        node_name: state.node_name,
        scope: infermesh_core::config::KeyScope::Admin.as_str(),
        mesh_active,
        peer_count,
        total_mesh_requests,
        peers,
        local_models,
        mesh_models,
        recent_routes,
        auth_keys,
    })
    .into_response()
}

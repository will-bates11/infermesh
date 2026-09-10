use axum::Json;
use axum::extract::State;
use infermesh_net::metrics::MetricsSnapshot;
use serde::Serialize;

use crate::proxy::AppState;

#[derive(Serialize)]
pub struct StatusResponse {
    pub node_name: String,
    pub mesh_active: bool,
    pub peer_count: usize,
    /// Sum of successful + failed mesh requests across every connected peer.
    /// Easier to consume than scraping per-peer metrics for a top-line number.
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
}

#[derive(Serialize)]
pub struct MeshModelEntry {
    pub model: String,
    pub peer: String,
}

pub async fn status(State(state): State<AppState>) -> Json<StatusResponse> {
    let local_models = match state.backend.list_models().await {
        Ok(tags) => tags.models.iter().map(|m| m.name.clone()).collect(),
        Err(_) => Vec::new(),
    };

    let (mesh_active, peer_count, peers, mesh_models, total_mesh_requests) =
        if let Some(mesh) = &state.mesh {
            let connected = mesh.connected_peers().await;
            let peer_count = connected.len();
            let total_mesh_requests: u64 = connected
                .iter()
                .map(|p| p.metrics.successes + p.metrics.failures)
                .sum();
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
        mesh_active,
        peer_count,
        total_mesh_requests,
        peers,
        local_models,
        mesh_models,
        recent_routes,
        auth_keys,
    })
}

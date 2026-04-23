use axum::Json;
use axum::extract::State;
use meshgpu_net::metrics::MetricsSnapshot;
use serde::Serialize;

use crate::proxy::AppState;

#[derive(Serialize)]
pub struct StatusResponse {
    pub node_name: String,
    pub mesh_active: bool,
    pub peer_count: usize,
    pub peers: Vec<PeerStatusEntry>,
    pub local_models: Vec<String>,
    pub mesh_models: Vec<MeshModelEntry>,
}

#[derive(Serialize)]
pub struct PeerStatusEntry {
    pub node_name: String,
    pub addr: String,
    pub model_count: usize,
    pub routing_score: u64,
    pub metrics: MetricsSnapshot,
}

#[derive(Serialize)]
pub struct MeshModelEntry {
    pub model: String,
    pub peer: String,
}

pub async fn status(State(state): State<AppState>) -> Json<StatusResponse> {
    let local_models = match state.ollama.list_models().await {
        Ok(tags) => tags.models.iter().map(|m| m.name.clone()).collect(),
        Err(_) => Vec::new(),
    };

    let (mesh_active, peer_count, peers, mesh_models) = if let Some(mesh) = &state.mesh {
        let connected = mesh.connected_peers().await;
        let peer_count = connected.len();
        let peers: Vec<PeerStatusEntry> = connected
            .iter()
            .map(|(name, addr, models, metrics, score)| PeerStatusEntry {
                node_name: name.clone(),
                addr: addr.to_string(),
                model_count: models.len(),
                routing_score: *score,
                metrics: metrics.clone(),
            })
            .collect();

        let mesh_models: Vec<MeshModelEntry> = mesh
            .all_mesh_models()
            .await
            .into_iter()
            .map(|(model, peer)| MeshModelEntry { model, peer })
            .collect();

        (true, peer_count, peers, mesh_models)
    } else {
        (false, 0, Vec::new(), Vec::new())
    };

    let node_name = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    Json(StatusResponse {
        node_name,
        mesh_active,
        peer_count,
        peers,
        local_models,
        mesh_models,
    })
}

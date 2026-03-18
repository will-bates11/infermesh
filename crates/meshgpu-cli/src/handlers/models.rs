use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use meshgpu_core::openai_types::{ErrorResponse, Model, ModelsResponse};
use meshgpu_core::translate::ollama_models_to_openai;

use crate::proxy::AppState;

pub async fn list_models(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    let mut response = match state.ollama.list_models().await {
        Ok(tags) => ollama_models_to_openai(&tags),
        Err(_) => ModelsResponse {
            object: "list".to_string(),
            data: Vec::new(),
        },
    };

    // Add mesh models
    if let Some(mesh) = &state.mesh {
        for (model_name, peer_name) in mesh.all_mesh_models().await {
            // Avoid duplicates
            if !response.data.iter().any(|m| m.id == model_name) {
                response.data.push(Model {
                    id: model_name,
                    object: "model".to_string(),
                    created: 0,
                    owned_by: format!("mesh:{peer_name}"),
                });
            }
        }
    }

    Ok(Json(serde_json::to_value(response).unwrap()))
}

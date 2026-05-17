use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use meshgpu_core::openai_types::{Model, ModelsResponse};
use meshgpu_core::translate::ollama_models_to_openai;

use crate::handlers::common::{OaiErrorResponse, oai_error};
use crate::proxy::AppState;

pub async fn list_models(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, OaiErrorResponse> {
    let backend_result = state.backend.list_models().await;

    let mut response = match &backend_result {
        Ok(tags) => ollama_models_to_openai(tags),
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

    // If the local backend is unreachable and no models are available anywhere,
    // tell the client the service is degraded rather than returning a
    // misleading empty list.
    if backend_result.is_err() && response.data.is_empty() {
        return Err(oai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "local backend is unreachable and no mesh models are available",
            "service_unavailable",
            None,
        ));
    }

    serde_json::to_value(response).map(Json).map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to serialize response: {e}"),
            "internal_error",
            None,
        )
    })
}

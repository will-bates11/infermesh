use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use meshgpu_core::openai_types::{ErrorBody, ErrorResponse, Model, ModelsResponse};
use meshgpu_core::translate::ollama_models_to_openai;

use crate::proxy::AppState;

pub async fn list_models(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    let ollama_result = state.ollama.list_models().await;

    let mut response = match &ollama_result {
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

    // If Ollama is unreachable and no models are available anywhere, tell the
    // client the service is degraded rather than returning a misleading empty list.
    if ollama_result.is_err() && response.data.is_empty() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: "Ollama is unreachable and no mesh models are available".to_string(),
                    r#type: "service_unavailable".to_string(),
                    code: None,
                },
            }),
        ));
    }

    serde_json::to_value(response).map(Json).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!("Failed to serialize response: {e}"),
                    r#type: "internal_error".to_string(),
                    code: None,
                },
            }),
        )
    })
}

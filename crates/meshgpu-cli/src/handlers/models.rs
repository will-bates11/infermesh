use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use meshgpu_core::openai_types::{ErrorBody, ErrorResponse};
use meshgpu_core::translate::ollama_models_to_openai;

use crate::proxy::AppState;

pub async fn list_models(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    match state.ollama.list_models().await {
        Ok(tags) => {
            let response = ollama_models_to_openai(&tags);
            Ok(Json(serde_json::to_value(response).unwrap()))
        }
        Err(e) => Err((
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!("Ollama error: {e}"),
                    r#type: "upstream_error".to_string(),
                    code: None,
                },
            }),
        )),
    }
}

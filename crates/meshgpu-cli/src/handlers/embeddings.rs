use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use meshgpu_core::ollama_types::OllamaEmbedRequest;
use meshgpu_core::openai_types::{
    EmbeddingObject, EmbeddingRequest, EmbeddingResponse, EmbeddingUsage, ErrorBody, ErrorResponse,
};

use crate::proxy::{AppState, OaiJson};

pub async fn embeddings(
    State(state): State<AppState>,
    OaiJson(req): OaiJson<EmbeddingRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<ErrorResponse>)> {
    let ollama_req = OllamaEmbedRequest {
        model: req.model.clone(),
        input: req.input,
    };

    let result = state.ollama.embed(&ollama_req).await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!("Ollama embed error: {e}"),
                    r#type: "upstream_error".to_string(),
                    code: None,
                },
            }),
        )
    })?;

    let data: Vec<EmbeddingObject> = result
        .embeddings
        .into_iter()
        .enumerate()
        .map(|(index, embedding)| EmbeddingObject {
            object: "embedding".to_string(),
            index,
            embedding,
        })
        .collect();

    let prompt_tokens = result.prompt_eval_count.unwrap_or(0);
    let response = EmbeddingResponse {
        object: "list".to_string(),
        model: result.model,
        data,
        usage: EmbeddingUsage {
            prompt_tokens,
            total_tokens: prompt_tokens,
        },
    };

    Ok(Json(response))
}

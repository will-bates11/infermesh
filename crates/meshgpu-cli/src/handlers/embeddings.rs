use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use meshgpu_core::ollama_client::OllamaError;
use meshgpu_core::ollama_types::{OllamaEmbedRequest, OllamaEmbedResponse};
use meshgpu_core::openai_types::{
    EmbeddingObject, EmbeddingRequest, EmbeddingResponse, EmbeddingUsage, ErrorBody, ErrorResponse,
};
use meshgpu_net::mesh::Mesh;
use meshgpu_net::relay::{MAX_RELAY_RESPONSE_BYTES, RelayHeader};
use std::sync::Arc;

use crate::proxy::{AppState, OaiJson};

pub async fn embeddings(
    State(state): State<AppState>,
    OaiJson(req): OaiJson<EmbeddingRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<ErrorResponse>)> {
    let ollama_req = OllamaEmbedRequest {
        model: req.model.clone(),
        input: req.input,
    };

    match state.ollama.embed(&ollama_req).await {
        Ok(result) => Ok(Json(embed_response_from_ollama(result))),
        Err(e) => {
            let status = match &e {
                OllamaError::Api { status: 404, .. } => StatusCode::NOT_FOUND,
                _ => StatusCode::BAD_GATEWAY,
            };

            if let Some(mesh) = &state.mesh
                && (status == StatusCode::NOT_FOUND || status == StatusCode::BAD_GATEWAY)
            {
                tracing::info!(
                    model = %ollama_req.model,
                    status = %status,
                    "local Ollama failed for embeddings, trying mesh peers",
                );
                return mesh_embeddings(mesh, &ollama_req).await.map(Json);
            }

            Err((
                status,
                Json(ErrorResponse {
                    error: ErrorBody {
                        message: format!("Ollama embed error: {e}"),
                        r#type: "upstream_error".to_string(),
                        code: None,
                    },
                }),
            ))
        }
    }
}

fn embed_response_from_ollama(result: OllamaEmbedResponse) -> EmbeddingResponse {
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
    EmbeddingResponse {
        object: "list".to_string(),
        model: result.model,
        data,
        usage: EmbeddingUsage {
            prompt_tokens,
            total_tokens: prompt_tokens,
        },
    }
}

async fn mesh_embeddings(
    mesh: &Arc<Mesh>,
    ollama_req: &OllamaEmbedRequest,
) -> Result<EmbeddingResponse, (StatusCode, Json<ErrorResponse>)> {
    let peers = mesh.find_peers_for_model(&ollama_req.model).await;
    if peers.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!(
                        "Model '{}' not available locally or on mesh",
                        ollama_req.model
                    ),
                    r#type: "model_not_found".to_string(),
                    code: None,
                },
            }),
        ));
    }

    let body = serde_json::to_vec(ollama_req).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!("Failed to serialize request: {e}"),
                    r#type: "internal_error".to_string(),
                    code: None,
                },
            }),
        )
    })?;

    let header = RelayHeader {
        method: "embed".to_string(),
        stream: false,
    };

    let mut last_error: Option<(StatusCode, Json<ErrorResponse>)> = None;
    for peer in &peers {
        let guard = peer.metrics.start_request();
        let send_result =
            meshgpu_net::relay::send_relay_request(&peer.connection, &header, &body).await;
        let mut recv = match send_result {
            Ok(r) => r,
            Err(e) => {
                peer.metrics.record_failure(guard);
                last_error = Some((
                    StatusCode::BAD_GATEWAY,
                    Json(ErrorResponse {
                        error: ErrorBody {
                            message: format!("Mesh relay error: {e}"),
                            r#type: "mesh_error".to_string(),
                            code: None,
                        },
                    }),
                ));
                continue;
            }
        };

        let data = match recv.read_to_end(MAX_RELAY_RESPONSE_BYTES).await {
            Ok(d) => d,
            Err(e) => {
                peer.metrics.record_failure(guard);
                last_error = Some((
                    StatusCode::BAD_GATEWAY,
                    Json(ErrorResponse {
                        error: ErrorBody {
                            message: format!("Error reading peer response: {e}"),
                            r#type: "mesh_error".to_string(),
                            code: None,
                        },
                    }),
                ));
                continue;
            }
        };

        match serde_json::from_slice::<OllamaEmbedResponse>(&data) {
            Ok(result) => {
                peer.metrics.record_success(guard);
                return Ok(embed_response_from_ollama(result));
            }
            Err(e) => {
                peer.metrics.record_failure(guard);
                last_error = Some((
                    StatusCode::BAD_GATEWAY,
                    Json(ErrorResponse {
                        error: ErrorBody {
                            message: format!("Invalid peer response: {e}"),
                            r#type: "mesh_error".to_string(),
                            code: None,
                        },
                    }),
                ));
            }
        }
    }

    Err(last_error.expect("peers is non-empty so last_error must be set"))
}

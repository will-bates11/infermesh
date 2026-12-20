use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use infermesh_core::ollama_types::{OllamaEmbedRequest, OllamaEmbedResponse};
use infermesh_core::openai_types::{
    EmbeddingObject, EmbeddingRequest, EmbeddingResponse, EmbeddingUsage,
};
use infermesh_net::mesh::Mesh;
use infermesh_net::relay::{MAX_RELAY_RESPONSE_BYTES, RelayMethod};
use std::sync::Arc;

use crate::auth::{Caller, CallerId};
use crate::handlers::common::{
    OaiErrorResponse, extract_request_id, map_relay_read_to_end_error, oai_error, relay_outcome,
};
use crate::proxy::{AppState, OaiJson};

pub async fn embeddings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(caller_id): Extension<CallerId>,
    OaiJson(req): OaiJson<EmbeddingRequest>,
) -> Result<impl IntoResponse, OaiErrorResponse> {
    let caller = Caller::new(state.auth.clone(), caller_id);
    crate::handlers::common::validate_model(&req.model)?;
    crate::handlers::common::validate_embedding_input(&req.input)?;
    let ollama_req = OllamaEmbedRequest {
        model: req.model.clone(),
        input: req.input,
    };
    let request_id = extract_request_id(&headers);

    match state.backend.embed(&ollama_req).await {
        Ok(result) => {
            let resp = embed_response_from_ollama(result);
            // Embeddings produce no completion tokens.
            caller.record(resp.usage.prompt_tokens, 0);
            Ok(Json(resp))
        }
        Err(e) => {
            let status = if e.is_model_not_found() {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_GATEWAY
            };

            let local_err = oai_error(
                status,
                format!("backend embed error: {e}"),
                "upstream_error",
                None,
            );

            if let Some(mesh) = &state.mesh
                && (status == StatusCode::NOT_FOUND || status == StatusCode::BAD_GATEWAY)
            {
                tracing::info!(
                    model = %ollama_req.model,
                    status = %status,
                    "local backend failed for embeddings, trying mesh peers",
                );
                let mesh_result = mesh_embeddings(mesh, &ollama_req, request_id.as_deref())
                    .await
                    .map(|resp| {
                        caller.record(resp.usage.prompt_tokens, 0);
                        Json(resp)
                    });
                return crate::handlers::common::after_mesh_fallback(local_err, mesh_result);
            }

            Err(local_err)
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
    request_id: Option<&str>,
) -> Result<EmbeddingResponse, OaiErrorResponse> {
    let peers = mesh.find_peers_for_model(&ollama_req.model).await;
    if peers.is_empty() {
        return Err(oai_error(
            StatusCode::NOT_FOUND,
            format!(
                "Model '{}' not available locally or on mesh",
                ollama_req.model
            ),
            crate::handlers::common::MODEL_NOT_FOUND,
            None,
        ));
    }

    let body = serde_json::to_vec(ollama_req).map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to serialize request: {e}"),
            "internal_error",
            None,
        )
    })?;

    let mut header = mesh.signed_relay_header(RelayMethod::Embed, false, &body);
    if let Some(id) = request_id {
        header = header.with_request_id(id);
    }

    let mut last_error: Option<OaiErrorResponse> = None;
    for (attempt, peer) in peers.iter().enumerate() {
        // Every peer past the first is a fallback reached only because an
        // earlier candidate failed.
        if attempt > 0 {
            infermesh_net::prom::record_failover();
        }

        let node = peer.capabilities.node_name.as_str();
        // Taken before the request starts, as chat and completions do, so the
        // logged score is the one the routing decision was made on.
        let score = peer.metrics.score_with_weights(mesh.score_weights());
        let route_model =
            crate::handlers::common::route_model_name(&peer.capabilities, &ollama_req.model);
        let model = route_model.as_str();

        let guard = peer.metrics.start_request();
        let started = std::time::Instant::now();
        let send_result =
            infermesh_net::relay::send_relay_request(&peer.connection, &header, &body).await;
        let mut recv = match send_result {
            Ok(r) => r,
            Err(e) => {
                peer.metrics.record_failure(guard);
                mesh.record_route(model, node, score, false);
                infermesh_net::prom::record_peer_relay(
                    node,
                    "failure",
                    started.elapsed().as_secs_f64(),
                );
                last_error = Some(oai_error(
                    StatusCode::BAD_GATEWAY,
                    format!("Mesh relay error: {e}"),
                    "mesh_error",
                    None,
                ));
                continue;
            }
        };

        let data = match recv.read_to_end(MAX_RELAY_RESPONSE_BYTES).await {
            Ok(d) => d,
            Err(e) => {
                peer.metrics.record_failure(guard);
                mesh.record_route(model, node, score, false);
                let err = map_relay_read_to_end_error(node, &e);
                infermesh_net::prom::record_peer_relay(
                    node,
                    relay_outcome(err.0),
                    started.elapsed().as_secs_f64(),
                );
                last_error = Some(err);
                continue;
            }
        };

        match serde_json::from_slice::<OllamaEmbedResponse>(&data) {
            Ok(result) => {
                peer.metrics.record_success(guard);
                mesh.record_route(model, node, score, true);
                infermesh_net::prom::record_peer_relay(
                    node,
                    "success",
                    started.elapsed().as_secs_f64(),
                );
                return Ok(embed_response_from_ollama(result));
            }
            Err(e) => {
                peer.metrics.record_failure(guard);
                mesh.record_route(model, node, score, false);
                infermesh_net::prom::record_peer_relay(
                    node,
                    "failure",
                    started.elapsed().as_secs_f64(),
                );
                last_error = Some(oai_error(
                    StatusCode::BAD_GATEWAY,
                    format!("Invalid peer response: {e}"),
                    "mesh_error",
                    None,
                ));
            }
        }
    }

    Err(last_error.expect("peers is non-empty so last_error must be set"))
}

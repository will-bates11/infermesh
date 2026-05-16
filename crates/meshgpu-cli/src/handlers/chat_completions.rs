use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use meshgpu_core::ollama_client::OllamaError;
use meshgpu_core::ollama_types::OllamaChatResponse;
use meshgpu_core::openai_types::*;
use meshgpu_core::translate::{
    chat_request_to_ollama, map_finish_reason, ollama_chat_to_openai, ollama_tool_calls_to_openai,
};
use meshgpu_net::mesh::Mesh;
use meshgpu_net::relay::{MAX_RELAY_RESPONSE_BYTES, RelayHeader};
use std::sync::Arc;
use tokio_stream::StreamExt;

use crate::proxy::{AppState, OaiJson};

fn generate_id() -> String {
    format!("chatcmpl-{}", uuid::Uuid::new_v4().simple())
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub async fn chat_completions(
    State(state): State<AppState>,
    OaiJson(req): OaiJson<ChatCompletionRequest>,
) -> Result<axum::response::Response, (StatusCode, Json<ErrorResponse>)> {
    if let Some(n) = req.n
        && n > 1
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!(
                        "n={n} is not supported; only n=1 is implemented for chat completions"
                    ),
                    r#type: "invalid_request_error".to_string(),
                    code: Some("unsupported_parameter".to_string()),
                },
            }),
        ));
    }

    let stream = req.stream.unwrap_or(false);

    // Try local first
    let local_result = if stream {
        handle_streaming(state.clone(), req.clone()).await
    } else {
        handle_non_streaming(state.clone(), req.clone()).await
    };

    // If local succeeded, return it
    if local_result.is_ok() {
        return local_result;
    }

    // Fall back to mesh when the local Ollama can't serve this request:
    //   - 404: model not pulled locally; another peer may have it
    //   - 502: local Ollama unreachable or returned a non-success status
    //          (covered by mapping HTTP/transport errors to BAD_GATEWAY)
    // 4xx other than 404 are caller errors that mesh peers won't fix; 5xx
    // mapped to 500 are response-parse failures on our side so retrying
    // would hit the same bug.
    if let (Some(mesh), Err((status, _))) = (&state.mesh, &local_result)
        && (*status == StatusCode::NOT_FOUND || *status == StatusCode::BAD_GATEWAY)
    {
        tracing::info!(model = %req.model, status = %status, "local Ollama failed, trying mesh peers");
        return handle_mesh_chat(mesh, &req, stream).await;
    }

    // Return the original local error
    local_result
}

async fn handle_non_streaming(
    state: AppState,
    req: ChatCompletionRequest,
) -> Result<axum::response::Response, (StatusCode, Json<ErrorResponse>)> {
    let ollama_req = chat_request_to_ollama(&req, false);

    let resp = state.ollama.chat(&ollama_req).await.map_err(|e| {
        let status = match &e {
            OllamaError::Api { status: 404, .. } => StatusCode::NOT_FOUND,
            _ => StatusCode::BAD_GATEWAY,
        };
        (
            status,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!("Ollama error: {e}"),
                    r#type: "upstream_error".to_string(),
                    code: None,
                },
            }),
        )
    })?;

    let ollama_resp: OllamaChatResponse = resp.json().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!("Failed to parse Ollama response: {e}"),
                    r#type: "internal_error".to_string(),
                    code: None,
                },
            }),
        )
    })?;

    let id = generate_id();
    let created = now_unix();
    let response = ollama_chat_to_openai(&ollama_resp, &id, created);
    Ok(Json(response).into_response())
}

async fn handle_streaming(
    state: AppState,
    req: ChatCompletionRequest,
) -> Result<axum::response::Response, (StatusCode, Json<ErrorResponse>)> {
    let ollama_req = chat_request_to_ollama(&req, true);

    let resp = state.ollama.chat(&ollama_req).await.map_err(|e| {
        let status = match &e {
            OllamaError::Api { status: 404, .. } => StatusCode::NOT_FOUND,
            _ => StatusCode::BAD_GATEWAY,
        };
        (
            status,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!("Ollama error: {e}"),
                    r#type: "upstream_error".to_string(),
                    code: None,
                },
            }),
        )
    })?;

    let id = generate_id();
    let created = now_unix();
    let model = req.model.clone();
    let include_usage = req
        .stream_options
        .as_ref()
        .and_then(|o| o.include_usage)
        .unwrap_or(false);

    let byte_stream = resp.bytes_stream();

    let stream = async_stream::stream! {
        // Send initial chunk with role
        let initial_chunk = ChatCompletionChunk {
            id: id.clone(),
            object: "chat.completion.chunk".to_string(),
            created,
            model: model.clone(),
            choices: vec![ChatChunkChoice {
                index: 0,
                delta: ChatDelta {
                    role: Some("assistant".to_string()),
                    content: Some(String::new()),
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };
        match serde_json::to_string(&initial_chunk) {
            Ok(json) => yield Ok::<_, std::convert::Infallible>(Event::default().data(json)),
            Err(e) => {
                tracing::error!("Failed to serialize initial chunk: {e}");
                return;
            }
        }

        tokio::pin!(byte_stream);

        // Pre-allocated byte buffer to avoid splitting multi-byte UTF-8 sequences across chunks.
        let mut buffer: Vec<u8> = Vec::with_capacity(8192);

        while let Some(chunk_result) = byte_stream.next().await {
            let bytes = match chunk_result {
                Ok(b) => b,
                Err(e) => {
                    let err_payload = serde_json::json!({
                        "error": {"message": format!("Stream error: {e}"), "type": "stream_error"}
                    });
                    match serde_json::to_string(&err_payload) {
                        Ok(json) => yield Ok::<_, std::convert::Infallible>(
                            Event::default().event("error").data(json)
                        ),
                        Err(se) => tracing::error!("Failed to serialize error payload: {se}"),
                    }
                    break;
                }
            };
            buffer.extend_from_slice(&bytes);

            // Ollama streams newline-delimited JSON; \n is always a single byte in UTF-8.
            while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                let line_bytes = buffer[..pos].to_vec();
                buffer.drain(..=pos);

                let line = match String::from_utf8(line_bytes) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }

                let ollama_chunk: OllamaChatResponse = match serde_json::from_str(line) {
                    Ok(c) => c,
                    Err(_) => continue,
                };

                let tool_calls = ollama_tool_calls_to_openai(
                    ollama_chunk.message.tool_calls.as_ref(),
                );

                if ollama_chunk.done {
                    let finish = if tool_calls.is_some() {
                        "tool_calls"
                    } else {
                        map_finish_reason(ollama_chunk.done_reason.as_deref())
                    };
                    let final_chunk = ChatCompletionChunk {
                        id: id.clone(),
                        object: "chat.completion.chunk".to_string(),
                        created,
                        model: model.clone(),
                        choices: vec![ChatChunkChoice {
                            index: 0,
                            delta: ChatDelta {
                                role: None,
                                content: None,
                                tool_calls,
                            },
                            finish_reason: Some(finish.to_string()),
                        }],
                        usage: None,
                    };
                    match serde_json::to_string(&final_chunk) {
                        Ok(json) => yield Ok::<_, std::convert::Infallible>(Event::default().data(json)),
                        Err(e) => {
                            tracing::error!("Failed to serialize final chunk: {e}");
                            break;
                        }
                    }

                    if include_usage {
                        let usage_chunk = ChatCompletionChunk {
                            id: id.clone(),
                            object: "chat.completion.chunk".to_string(),
                            created,
                            model: model.clone(),
                            choices: Vec::new(),
                            usage: Some(Usage {
                                prompt_tokens: ollama_chunk.prompt_eval_count.unwrap_or(0),
                                completion_tokens: ollama_chunk.eval_count.unwrap_or(0),
                                total_tokens: ollama_chunk.prompt_eval_count.unwrap_or(0)
                                    + ollama_chunk.eval_count.unwrap_or(0),
                            }),
                        };
                        if let Ok(json) = serde_json::to_string(&usage_chunk) {
                            yield Ok::<_, std::convert::Infallible>(Event::default().data(json));
                        }
                    }

                    yield Ok::<_, std::convert::Infallible>(Event::default().data("[DONE]"));
                } else {
                    let chunk = ChatCompletionChunk {
                        id: id.clone(),
                        object: "chat.completion.chunk".to_string(),
                        created,
                        model: model.clone(),
                        choices: vec![ChatChunkChoice {
                            index: 0,
                            delta: ChatDelta {
                                role: None,
                                content: Some(ollama_chunk.message.content.clone()),
                                tool_calls,
                            },
                            finish_reason: None,
                        }],
                        usage: None,
                    };
                    match serde_json::to_string(&chunk) {
                        Ok(json) => yield Ok::<_, std::convert::Infallible>(Event::default().data(json)),
                        Err(e) => {
                            tracing::error!("Failed to serialize chunk: {e}");
                            break;
                        }
                    }
                }
            }
        }
    };

    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}

/// Try to forward a chat request to mesh peers with fallback.
async fn handle_mesh_chat(
    mesh: &Arc<Mesh>,
    req: &ChatCompletionRequest,
    stream: bool,
) -> Result<axum::response::Response, (StatusCode, Json<ErrorResponse>)> {
    let peers = mesh.find_peers_for_model(&req.model).await;

    if peers.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: ErrorBody {
                    message: format!("Model '{}' not available locally or on mesh", req.model),
                    r#type: "model_not_found".to_string(),
                    code: None,
                },
            }),
        ));
    }

    let mut last_error = None;

    for peer in &peers {
        tracing::info!(
            model = %req.model,
            peer = %peer.capabilities.node_name,
            score = peer.metrics.score(),
            "trying model on peer"
        );

        let guard = peer.metrics.start_request();

        match try_mesh_chat_peer(peer, req, stream).await {
            Ok(response) => {
                peer.metrics.record_success(guard);
                return Ok(response);
            }
            Err(e) => {
                peer.metrics.record_failure(guard);
                tracing::warn!(
                    peer = %peer.capabilities.node_name,
                    error = %e.1.error.message,
                    "peer failed"
                );
                last_error = Some(e);
            }
        }
    }

    // All peers failed -- return last error. peers is non-empty so last_error is always Some.
    Err(last_error.expect("peers is non-empty so last_error must be set"))
}

/// Attempt a single mesh chat request to one peer.
async fn try_mesh_chat_peer(
    peer: &meshgpu_net::mesh::ConnectedPeer,
    req: &ChatCompletionRequest,
    stream: bool,
) -> Result<axum::response::Response, (StatusCode, Json<ErrorResponse>)> {
    let ollama_req = chat_request_to_ollama(req, stream);
    let body = serde_json::to_vec(&ollama_req).map_err(|e| {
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
        method: "chat".to_string(),
        stream,
    };

    let mut recv = meshgpu_net::relay::send_relay_request(&peer.connection, &header, &body)
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse {
                    error: ErrorBody {
                        message: format!("Mesh relay error: {e}"),
                        r#type: "mesh_error".to_string(),
                        code: None,
                    },
                }),
            )
        })?;

    let id = generate_id();
    let created = now_unix();
    let model = req.model.clone();
    let include_usage = req
        .stream_options
        .as_ref()
        .and_then(|o| o.include_usage)
        .unwrap_or(false);

    if stream {
        let stream = async_stream::stream! {
            // Pre-allocated buffers to avoid reallocation on first use.
            let mut buffer: Vec<u8> = Vec::with_capacity(8192);
            let mut raw_buf = vec![0u8; 8192];
            // Delay the role chunk until the peer starts responding so we do
            // not commit output before confirming the peer is actually alive.
            let mut role_emitted = false;

            loop {
                match recv.read(&mut raw_buf).await {
                    Ok(Some(n)) => {
                        buffer.extend_from_slice(&raw_buf[..n]);

                        while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                            let line_bytes = buffer[..pos].to_vec();
                            buffer.drain(..=pos);

                            let line = match String::from_utf8(line_bytes) {
                                Ok(s) => s,
                                Err(_) => continue,
                            };
                            let line = line.trim();
                            if line.is_empty() { continue; }

                            let ollama_chunk: OllamaChatResponse =
                                match serde_json::from_str(line) {
                                    Ok(c) => c,
                                    Err(_) => continue,
                                };

                            let tool_calls = ollama_tool_calls_to_openai(
                                ollama_chunk.message.tool_calls.as_ref(),
                            );

                            // Emit the role chunk only once we know the peer is responding.
                            if !role_emitted && !ollama_chunk.done {
                                role_emitted = true;
                                let initial = ChatCompletionChunk {
                                    id: id.clone(),
                                    object: "chat.completion.chunk".to_string(),
                                    created,
                                    model: model.clone(),
                                    choices: vec![ChatChunkChoice {
                                        index: 0,
                                        delta: ChatDelta {
                                            role: Some("assistant".to_string()),
                                            content: Some(String::new()),
                                            tool_calls: None,
                                        },
                                        finish_reason: None,
                                    }],
                                    usage: None,
                                };
                                match serde_json::to_string(&initial) {
                                    Ok(json) => yield Ok::<_, std::convert::Infallible>(
                                        Event::default().data(json)
                                    ),
                                    Err(e) => {
                                        tracing::error!("Failed to serialize role chunk: {e}");
                                        return;
                                    }
                                }
                            }

                            if ollama_chunk.done {
                                let finish = if tool_calls.is_some() {
                                    "tool_calls"
                                } else {
                                    map_finish_reason(ollama_chunk.done_reason.as_deref())
                                };
                                let final_chunk = ChatCompletionChunk {
                                    id: id.clone(),
                                    object: "chat.completion.chunk".to_string(),
                                    created,
                                    model: model.clone(),
                                    choices: vec![ChatChunkChoice {
                                        index: 0,
                                        delta: ChatDelta {
                                            role: None,
                                            content: None,
                                            tool_calls,
                                        },
                                        finish_reason: Some(finish.to_string()),
                                    }],
                                    usage: None,
                                };
                                match serde_json::to_string(&final_chunk) {
                                    Ok(json) => yield Ok::<_, std::convert::Infallible>(
                                        Event::default().data(json)
                                    ),
                                    Err(e) => {
                                        tracing::error!("Failed to serialize final chunk: {e}");
                                        return;
                                    }
                                }

                                if include_usage {
                                    let usage_chunk = ChatCompletionChunk {
                                        id: id.clone(),
                                        object: "chat.completion.chunk".to_string(),
                                        created,
                                        model: model.clone(),
                                        choices: Vec::new(),
                                        usage: Some(Usage {
                                            prompt_tokens: ollama_chunk.prompt_eval_count.unwrap_or(0),
                                            completion_tokens: ollama_chunk.eval_count.unwrap_or(0),
                                            total_tokens: ollama_chunk.prompt_eval_count.unwrap_or(0)
                                                + ollama_chunk.eval_count.unwrap_or(0),
                                        }),
                                    };
                                    if let Ok(json) = serde_json::to_string(&usage_chunk) {
                                        yield Ok::<_, std::convert::Infallible>(
                                            Event::default().data(json)
                                        );
                                    }
                                }

                                yield Ok::<_, std::convert::Infallible>(
                                    Event::default().data("[DONE]")
                                );
                            } else {
                                let chunk = ChatCompletionChunk {
                                    id: id.clone(),
                                    object: "chat.completion.chunk".to_string(),
                                    created,
                                    model: model.clone(),
                                    choices: vec![ChatChunkChoice {
                                        index: 0,
                                        delta: ChatDelta {
                                            role: None,
                                            content: Some(ollama_chunk.message.content.clone()),
                                            tool_calls,
                                        },
                                        finish_reason: None,
                                    }],
                                    usage: None,
                                };
                                match serde_json::to_string(&chunk) {
                                    Ok(json) => yield Ok::<_, std::convert::Infallible>(
                                        Event::default().data(json)
                                    ),
                                    Err(e) => {
                                        tracing::error!("Failed to serialize chunk: {e}");
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let err_payload = serde_json::json!({
                            "error": {"message": format!("Stream error: {e}"), "type": "stream_error"}
                        });
                        match serde_json::to_string(&err_payload) {
                            Ok(json) => yield Ok::<_, std::convert::Infallible>(
                                Event::default().event("error").data(json)
                            ),
                            Err(se) => tracing::error!("Failed to serialize error payload: {se}"),
                        }
                        break;
                    }
                }
            }
        };
        Ok(Sse::new(stream)
            .keep_alive(KeepAlive::default())
            .into_response())
    } else {
        let data = recv.read_to_end(MAX_RELAY_RESPONSE_BYTES).await.map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse {
                    error: ErrorBody {
                        message: format!("Error reading peer response: {e}"),
                        r#type: "mesh_error".to_string(),
                        code: None,
                    },
                }),
            )
        })?;

        let ollama_resp: OllamaChatResponse = serde_json::from_slice(&data).map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse {
                    error: ErrorBody {
                        message: format!("Invalid peer response: {e}"),
                        r#type: "mesh_error".to_string(),
                        code: None,
                    },
                }),
            )
        })?;

        let response = ollama_chat_to_openai(&ollama_resp, &id, created);
        Ok(Json(response).into_response())
    }
}

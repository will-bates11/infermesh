use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::{Extension, Json};
use bytes::BytesMut;
use infermesh_core::ollama_types::OllamaGenerateResponse;
use infermesh_core::openai_types::*;
use infermesh_core::translate::{
    completion_request_to_ollama, map_finish_reason, ollama_generate_to_openai,
};
use infermesh_net::mesh::Mesh;
use infermesh_net::relay::{MAX_RELAY_RESPONSE_BYTES, RelayMethod};
use std::sync::Arc;
use tokio_stream::StreamExt;

use crate::auth::{Caller, CallerId};
use crate::handlers::common::{
    OaiErrorResponse, adopt_resolved_model, extract_request_id, map_relay_read_error,
    map_relay_read_to_end_error, now_unix, oai_error, pop_ndjson_line, text_completion_id,
};
use crate::proxy::{AppState, OaiJson};

pub async fn completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(caller_id): Extension<CallerId>,
    OaiJson(req): OaiJson<CompletionRequest>,
) -> Result<axum::response::Response, OaiErrorResponse> {
    let caller = Caller::new(state.auth.clone(), caller_id);
    crate::handlers::common::validate_model(&req.model)?;
    crate::handlers::common::validate_sampling(crate::handlers::common::Sampling {
        temperature: req.temperature,
        top_p: req.top_p,
        presence_penalty: req.presence_penalty,
        frequency_penalty: req.frequency_penalty,
        max_tokens: req.max_tokens,
    })?;
    if let Some(n) = req.n
        && n > 1
    {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            format!("n={n} is not supported; only n=1 is implemented for text completions"),
            "invalid_request_error",
            Some("unsupported_parameter"),
        ));
    }

    // The backend serves a single prompt per request. An array prompt with
    // zero or several entries is a batch the proxy does not support; reject it
    // explicitly instead of silently dropping the extra prompts.
    let Some(prompt) = req.prompt.as_single() else {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "batch prompts (an array with zero or more than one entry) are not supported; \
             send a single string prompt or a one-element array",
            "invalid_request_error",
            Some("unsupported_parameter"),
        ));
    };
    // Blank counts as empty. A whitespace-only prompt is the same client bug
    // as an empty one (an unfilled template) and would otherwise reach real
    // inference, so the guard trims rather than testing for zero length.
    if prompt.trim().is_empty() {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "prompt must not be empty",
            "invalid_request_error",
            Some("missing_required_parameter"),
        ));
    }

    let stream = req.stream.unwrap_or(false);
    let request_id = extract_request_id(&headers);

    // Try local first
    let local_result = if stream {
        handle_streaming(state.clone(), req.clone(), caller.clone()).await
    } else {
        handle_non_streaming(state.clone(), req.clone(), caller.clone()).await
    };

    if local_result.is_ok() {
        return local_result;
    }

    // Fall back to mesh when the local Ollama can't serve this request:
    //   - 404: model not pulled locally; another peer may have it
    //   - 502: local Ollama unreachable or returned a non-success status
    //          (covered by mapping HTTP/transport errors to BAD_GATEWAY)
    if let (Some(mesh), Err((status, _))) = (&state.mesh, &local_result)
        && (*status == StatusCode::NOT_FOUND || *status == StatusCode::BAD_GATEWAY)
    {
        tracing::info!(model = %req.model, status = %status, "local Ollama failed, trying mesh peers");
        let mesh_result =
            handle_mesh_completion(mesh, &req, stream, request_id.as_deref(), caller).await;
        return match local_result {
            Err(local_err) => crate::handlers::common::after_mesh_fallback(local_err, mesh_result),
            Ok(_) => mesh_result,
        };
    }

    local_result
}

async fn handle_non_streaming(
    state: AppState,
    req: CompletionRequest,
    caller: Caller,
) -> Result<axum::response::Response, OaiErrorResponse> {
    let ollama_req = completion_request_to_ollama(&req, false);

    let stream = state.backend.generate(&ollama_req).await.map_err(|e| {
        let status = if e.is_model_not_found() {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::BAD_GATEWAY
        };
        oai_error(
            status,
            format!("backend error: {e}"),
            "upstream_error",
            None,
        )
    })?;

    let body = collect_backend_stream(stream).await.map_err(|e| {
        oai_error(
            StatusCode::BAD_GATEWAY,
            format!("error reading backend response: {e}"),
            "upstream_error",
            None,
        )
    })?;

    let line = first_ndjson_line(&body).ok_or_else(|| {
        oai_error(
            StatusCode::BAD_GATEWAY,
            "backend returned no response line",
            "upstream_error",
            None,
        )
    })?;
    let ollama_resp: OllamaGenerateResponse = serde_json::from_slice(line).map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to parse backend response: {e}"),
            "internal_error",
            None,
        )
    })?;

    let id = text_completion_id();
    let created = now_unix();
    let response = ollama_generate_to_openai(&ollama_resp, &id, created);
    caller.record(
        response.usage.prompt_tokens,
        response.usage.completion_tokens,
    );
    Ok(Json(response).into_response())
}

async fn collect_backend_stream(
    mut stream: infermesh_core::backend::BackendStream,
) -> Result<Vec<u8>, std::io::Error> {
    let mut out = Vec::with_capacity(8192);
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out)
}

fn first_ndjson_line(buf: &[u8]) -> Option<&[u8]> {
    for line in buf.split(|&b| b == b'\n') {
        let start = line
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .unwrap_or(line.len());
        let end = line
            .iter()
            .rposition(|b| !b.is_ascii_whitespace())
            .map(|i| i + 1)
            .unwrap_or(start);
        if start < end {
            return Some(&line[start..end]);
        }
    }
    None
}

async fn handle_streaming(
    state: AppState,
    req: CompletionRequest,
    caller: Caller,
) -> Result<axum::response::Response, OaiErrorResponse> {
    let ollama_req = completion_request_to_ollama(&req, true);

    let byte_stream = state.backend.generate(&ollama_req).await.map_err(|e| {
        let status = if e.is_model_not_found() {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::BAD_GATEWAY
        };
        oai_error(
            status,
            format!("backend error: {e}"),
            "upstream_error",
            None,
        )
    })?;

    let id = text_completion_id();
    let created = now_unix();
    let model = req.model.clone();
    let include_usage = req
        .stream_options
        .as_ref()
        .and_then(|o| o.include_usage)
        .unwrap_or(false);

    let stream = async_stream::stream! {
        // The requested name until the backend's first chunk names the model
        // it resolved to, so streaming reports what non-streaming does.
        let mut model = model;
        tokio::pin!(byte_stream);

        let mut buffer = BytesMut::with_capacity(8192);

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

            // Ollama streams newline-delimited JSON.
            while let Some(line) = pop_ndjson_line(&mut buffer) {
                let ollama_chunk: OllamaGenerateResponse = match serde_json::from_str(&line) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                adopt_resolved_model(&mut model, &ollama_chunk.model);

                if ollama_chunk.done {
                    caller.record(
                        ollama_chunk.prompt_eval_count.unwrap_or(0),
                        ollama_chunk.eval_count.unwrap_or(0),
                    );

                    let finish = map_finish_reason(ollama_chunk.done_reason.as_deref());
                    let final_chunk = CompletionChunk {
                        id: id.clone(),
                        object: "text_completion".to_string(),
                        created,
                        model: model.clone(),
                        choices: vec![CompletionChunkChoice {
                            index: 0,
                            text: String::new(),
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
                        let usage_chunk = CompletionChunk {
                            id: id.clone(),
                            object: "text_completion".to_string(),
                            created,
                            model: model.clone(),
                            choices: Vec::new(),
                            usage: Some(Usage {
                                prompt_tokens: ollama_chunk.prompt_eval_count.unwrap_or(0),
                                completion_tokens: ollama_chunk.eval_count.unwrap_or(0),
                                total_tokens: ollama_chunk
                                    .prompt_eval_count
                                    .unwrap_or(0)
                                    .saturating_add(ollama_chunk.eval_count.unwrap_or(0)),
                            }),
                        };
                        if let Ok(json) = serde_json::to_string(&usage_chunk) {
                            yield Ok::<_, std::convert::Infallible>(Event::default().data(json));
                        }
                    }

                    yield Ok::<_, std::convert::Infallible>(Event::default().data("[DONE]"));
                } else {
                    let chunk = CompletionChunk {
                        id: id.clone(),
                        object: "text_completion".to_string(),
                        created,
                        model: model.clone(),
                        choices: vec![CompletionChunkChoice {
                            index: 0,
                            text: ollama_chunk.response.clone(),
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

    Ok(Sse::new(crate::shutdown::until_shutdown(stream))
        .keep_alive(KeepAlive::default())
        .into_response())
}

/// Try to forward a completion request to mesh peers with fallback.
async fn handle_mesh_completion(
    mesh: &Arc<Mesh>,
    req: &CompletionRequest,
    stream: bool,
    request_id: Option<&str>,
    caller: Caller,
) -> Result<axum::response::Response, OaiErrorResponse> {
    let peers = mesh.find_peers_for_model(&req.model).await;

    if peers.is_empty() {
        return Err(oai_error(
            StatusCode::NOT_FOUND,
            format!("Model '{}' not available locally or on mesh", req.model),
            crate::handlers::common::MODEL_NOT_FOUND,
            None,
        ));
    }

    let mut last_error = None;

    for (attempt, peer) in peers.iter().enumerate() {
        // Every peer past the first is a fallback we only reached because an
        // earlier candidate failed.
        if attempt > 0 {
            infermesh_net::prom::record_failover();
        }

        let node = peer.capabilities.node_name.as_str();
        let route_model = crate::handlers::common::route_model_name(&peer.capabilities, &req.model);
        let score = peer.metrics.score_with_weights(mesh.score_weights());
        tracing::info!(
            model = %req.model,
            peer = %node,
            score = score,
            "trying model on peer"
        );

        let guard = peer.metrics.start_request();
        let started = std::time::Instant::now();

        match try_mesh_completion_peer(mesh, peer, req, stream, request_id, caller.clone()).await {
            Ok(response) => {
                peer.metrics.record_success(guard);
                mesh.record_route(&route_model, node, score, true);
                infermesh_net::prom::record_peer_relay(
                    node,
                    "success",
                    started.elapsed().as_secs_f64(),
                );
                return Ok(response);
            }
            Err(e) => {
                peer.metrics.record_failure(guard);
                mesh.record_route(&route_model, node, score, false);
                infermesh_net::prom::record_peer_relay(
                    node,
                    crate::handlers::common::relay_outcome(e.0),
                    started.elapsed().as_secs_f64(),
                );
                tracing::warn!(
                    peer = %node,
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

/// Attempt a single mesh completion request to one peer.
async fn try_mesh_completion_peer(
    mesh: &Arc<Mesh>,
    peer: &infermesh_net::mesh::ConnectedPeer,
    req: &CompletionRequest,
    stream: bool,
    request_id: Option<&str>,
    caller: Caller,
) -> Result<axum::response::Response, OaiErrorResponse> {
    let ollama_req = completion_request_to_ollama(req, stream);
    let body = serde_json::to_vec(&ollama_req).map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to serialize request: {e}"),
            "internal_error",
            None,
        )
    })?;

    let mut header = mesh.signed_relay_header(RelayMethod::Generate, stream, &body);
    if let Some(id) = request_id {
        header = header.with_request_id(id);
    }

    let mut recv = infermesh_net::relay::send_relay_request(&peer.connection, &header, &body)
        .await
        .map_err(|e| {
            oai_error(
                StatusCode::BAD_GATEWAY,
                format!("Mesh relay error: {e}"),
                "mesh_error",
                None,
            )
        })?;

    let id = text_completion_id();
    let created = now_unix();
    let model = req.model.clone();
    let include_usage = req
        .stream_options
        .as_ref()
        .and_then(|o| o.include_usage)
        .unwrap_or(false);

    if stream {
        // #89: read the first chunk before committing to a streaming response
        // so a peer that opens the relay stream but yields nothing becomes a
        // failover-able Err instead of a broken SSE stream. See the chat
        // handler for the full rationale.
        let peer_name = peer.capabilities.node_name.clone();
        let mut seed_buf = vec![0u8; 8192];
        let seed = match recv.read(&mut seed_buf).await {
            Ok(Some(n)) if n > 0 => seed_buf[..n].to_vec(),
            Ok(_) => {
                return Err(oai_error(
                    StatusCode::BAD_GATEWAY,
                    "Mesh peer closed the relay stream without responding",
                    "mesh_error",
                    None,
                ));
            }
            // A peer that refuses the request resets the stream with a code
            // saying why. Classify it exactly as the non-streaming path does,
            // so a denial is 403 and a rate limit 429 whether or not the
            // caller asked to stream, and the relay outcome counters see it.
            Err(e) => return Err(map_relay_read_error(&peer_name, &e)),
        };

        let stream = async_stream::stream! {
            let mut buffer = BytesMut::with_capacity(8192);
            buffer.extend_from_slice(&seed);
            let mut raw_buf = vec![0u8; 8192];
            let mut model = model;

            loop {
                while let Some(line) = pop_ndjson_line(&mut buffer) {
                    let ollama_chunk: OllamaGenerateResponse =
                        match serde_json::from_str(&line) {
                            Ok(c) => c,
                            Err(_) => continue,
                        };
                    adopt_resolved_model(&mut model, &ollama_chunk.model);

                    if ollama_chunk.done {
                        caller.record(
                            ollama_chunk.prompt_eval_count.unwrap_or(0),
                            ollama_chunk.eval_count.unwrap_or(0),
                        );

                        let finish = map_finish_reason(ollama_chunk.done_reason.as_deref());
                        let final_chunk = CompletionChunk {
                            id: id.clone(),
                            object: "text_completion".to_string(),
                            created,
                            model: model.clone(),
                            choices: vec![CompletionChunkChoice {
                                index: 0,
                                text: String::new(),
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
                            let usage_chunk = CompletionChunk {
                                id: id.clone(),
                                object: "text_completion".to_string(),
                                created,
                                model: model.clone(),
                                choices: Vec::new(),
                                usage: Some(Usage {
                                    prompt_tokens: ollama_chunk.prompt_eval_count.unwrap_or(0),
                                    completion_tokens: ollama_chunk.eval_count.unwrap_or(0),
                                    total_tokens: ollama_chunk
                                        .prompt_eval_count
                                        .unwrap_or(0)
                                        .saturating_add(ollama_chunk.eval_count.unwrap_or(0)),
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
                        let chunk = CompletionChunk {
                            id: id.clone(),
                            object: "text_completion".to_string(),
                            created,
                            model: model.clone(),
                            choices: vec![CompletionChunkChoice {
                                index: 0,
                                text: ollama_chunk.response.clone(),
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

                match recv.read(&mut raw_buf).await {
                    Ok(Some(n)) => buffer.extend_from_slice(&raw_buf[..n]),
                    Ok(None) => break,
                    Err(e) => {
                        use infermesh_net::relay::RelayResetKind;
                        let (msg, ty) = match infermesh_net::relay::classify_read_error(&e) {
                            Some(RelayResetKind::Denied) => (
                                format!("Peer '{peer_name}' denied this request (trust policy)"),
                                "permission_denied",
                            ),
                            Some(RelayResetKind::RateLimited) => (
                                format!("Peer '{peer_name}' rate-limited this request"),
                                "rate_limit_exceeded",
                            ),
                            Some(RelayResetKind::UpstreamFailed) => (
                                format!(
                                    "Peer '{peer_name}' could not serve this request: \
                                     its backend failed"
                                ),
                                "mesh_error",
                            ),
                            Some(RelayResetKind::BadRequest) => (
                                format!(
                                    "Peer '{peer_name}' rejected this request as malformed \
                                     or unsupported"
                                ),
                                "mesh_error",
                            ),
                            // Pull-only refusals are not expected on an
                            // inference stream; report them as the
                            // unrecognized reset they are here.
                            Some(
                                RelayResetKind::PullNotPermitted
                                | RelayResetKind::TargetUnreachable,
                            )
                            | None => (
                                format!("Stream error from peer '{peer_name}': {e}"),
                                "stream_error",
                            ),
                        };
                        let err_payload = serde_json::json!({
                            "error": {"message": msg, "type": ty}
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
        Ok(Sse::new(crate::shutdown::until_shutdown(stream))
            .keep_alive(KeepAlive::default())
            .into_response())
    } else {
        let data = recv
            .read_to_end(MAX_RELAY_RESPONSE_BYTES)
            .await
            .map_err(|e| map_relay_read_to_end_error(&peer.capabilities.node_name, &e))?;

        let ollama_resp: OllamaGenerateResponse = serde_json::from_slice(&data).map_err(|e| {
            oai_error(
                StatusCode::BAD_GATEWAY,
                format!("Invalid peer response: {e}"),
                "mesh_error",
                None,
            )
        })?;

        let response = ollama_generate_to_openai(&ollama_resp, &id, created);
        caller.record(
            response.usage.prompt_tokens,
            response.usage.completion_tokens,
        );
        Ok(Json(response).into_response())
    }
}

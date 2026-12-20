use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::{Extension, Json};
use bytes::BytesMut;
use infermesh_core::ollama_types::OllamaChatResponse;
use infermesh_core::openai_types::*;
use infermesh_core::translate::{
    chat_request_to_ollama, map_finish_reason, ollama_chat_to_openai, ollama_tool_calls_to_openai,
};
use infermesh_net::mesh::Mesh;
use infermesh_net::relay::{MAX_RELAY_RESPONSE_BYTES, RelayMethod};
use std::sync::Arc;
use tokio_stream::StreamExt;

use crate::auth::{Caller, CallerId};
use crate::handlers::common::{
    OaiErrorResponse, adopt_resolved_model, chat_completion_id, extract_request_id,
    map_relay_read_error, map_relay_read_to_end_error, now_unix, oai_error, pop_ndjson_line,
};
use crate::proxy::{AppState, OaiJson};

pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Extension(caller_id): Extension<CallerId>,
    OaiJson(req): OaiJson<ChatCompletionRequest>,
) -> Result<axum::response::Response, OaiErrorResponse> {
    let caller = Caller::new(state.auth.clone(), caller_id);
    crate::handlers::common::validate_model(&req.model)?;
    if req.messages.is_empty() {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "messages must contain at least one message",
            "invalid_request_error",
            Some("missing_required_parameter"),
        ));
    }
    // A conversation carrying no text, no images, and no tool calls has
    // nothing to infer from. `messages: []` is refused just above; this is the
    // same mistake one level in, typically an unfilled prompt template, and it
    // would otherwise burn a real inference on whitespace. An image-only or
    // tool-call-only message is legitimate, so both count as content.
    let has_content = req.messages.iter().any(|m| {
        m.tool_calls.is_some()
            || m.content
                .as_ref()
                .is_some_and(|c| !c.to_text().trim().is_empty() || !c.extract_images().is_empty())
    });
    if !has_content {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "messages must contain some content",
            "invalid_request_error",
            Some("missing_required_parameter"),
        ));
    }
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
            format!("n={n} is not supported; only n=1 is implemented for chat completions"),
            "invalid_request_error",
            Some("unsupported_parameter"),
        ));
    }

    // Local backends take images as base64 data URIs only. A hosted http(s)
    // image URL can't be fetched server-side (that would be an SSRF vector),
    // so reject it explicitly instead of dropping the image and answering on
    // text alone.
    if let Some(url) = req.messages.iter().find_map(|m| {
        m.content
            .as_ref()
            .and_then(|c| c.first_non_data_image_url())
    }) {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            format!(
                "hosted image URLs are not supported ({url}); \
                 inline the image as a base64 data: URI"
            ),
            "invalid_request_error",
            Some("unsupported_parameter"),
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
        let mesh_result = handle_mesh_chat(mesh, &req, stream, request_id.as_deref(), caller).await;
        return match local_result {
            Err(local_err) => crate::handlers::common::after_mesh_fallback(local_err, mesh_result),
            Ok(_) => mesh_result,
        };
    }

    // Return the original local error
    local_result
}

async fn handle_non_streaming(
    state: AppState,
    req: ChatCompletionRequest,
    caller: Caller,
) -> Result<axum::response::Response, OaiErrorResponse> {
    let ollama_req = chat_request_to_ollama(&req, false);

    let stream = state.backend.chat(&ollama_req).await.map_err(|e| {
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

    // Non-streaming chat returns exactly one NDJSON line from the backend.
    let line = first_ndjson_line(&body).ok_or_else(|| {
        oai_error(
            StatusCode::BAD_GATEWAY,
            "backend returned no response line",
            "upstream_error",
            None,
        )
    })?;
    let ollama_resp: OllamaChatResponse = serde_json::from_slice(line).map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to parse backend response: {e}"),
            "internal_error",
            None,
        )
    })?;

    let id = chat_completion_id();
    let created = now_unix();
    let response = ollama_chat_to_openai(&ollama_resp, &id, created);
    caller.record(
        response.usage.prompt_tokens,
        response.usage.completion_tokens,
    );
    Ok(Json(response).into_response())
}

/// Drain a BackendStream into a single Vec<u8> for non-streaming callers.
async fn collect_backend_stream(
    mut stream: infermesh_core::backend::BackendStream,
) -> Result<Vec<u8>, std::io::Error> {
    let mut out = Vec::with_capacity(8192);
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out)
}

/// Pick the first non-empty NDJSON line from a byte buffer.
fn first_ndjson_line(buf: &[u8]) -> Option<&[u8]> {
    for line in buf.split(|&b| b == b'\n') {
        let trimmed = trim_ascii_whitespace(line);
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    None
}

fn trim_ascii_whitespace(s: &[u8]) -> &[u8] {
    let start = s
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(start);
    &s[start..end]
}

async fn handle_streaming(
    state: AppState,
    req: ChatCompletionRequest,
    caller: Caller,
) -> Result<axum::response::Response, OaiErrorResponse> {
    let ollama_req = chat_request_to_ollama(&req, true);

    let byte_stream = state.backend.chat(&ollama_req).await.map_err(|e| {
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

    let id = chat_completion_id();
    let created = now_unix();
    let model = req.model.clone();
    let include_usage = req
        .stream_options
        .as_ref()
        .and_then(|o| o.include_usage)
        .unwrap_or(false);

    let stream = async_stream::stream! {
        // Starts as the name the caller sent and becomes the name the backend
        // resolved it to (`mistral` -> `mistral:latest`) as soon as the first
        // chunk arrives, so every chunk reports the same name the
        // non-streaming path does.
        let mut model = model;
        // The role chunk waits for the backend's first chunk for that reason:
        // sent any earlier it could only carry the requested name.
        let mut role_emitted = false;

        tokio::pin!(byte_stream);

        // BytesMut keeps line splitting at O(1) instead of the O(n) Vec::drain
        // we'd pay per line. Capacity is a starting hint, the buffer grows.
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
                let ollama_chunk: OllamaChatResponse = match serde_json::from_str(&line) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                adopt_resolved_model(&mut model, &ollama_chunk.model);

                if !role_emitted {
                    role_emitted = true;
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
                }

                let tool_calls = ollama_tool_calls_to_openai(
                    ollama_chunk.message.tool_calls.as_ref(),
                );

                if ollama_chunk.done {
                    // Attribute token usage to the caller regardless of whether
                    // the client asked for a usage chunk in the stream.
                    caller.record(
                        ollama_chunk.prompt_eval_count.unwrap_or(0),
                        ollama_chunk.eval_count.unwrap_or(0),
                    );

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

    Ok(Sse::new(crate::shutdown::until_shutdown(stream))
        .keep_alive(KeepAlive::default())
        .into_response())
}

/// Try to forward a chat request to mesh peers with fallback.
async fn handle_mesh_chat(
    mesh: &Arc<Mesh>,
    req: &ChatCompletionRequest,
    stream: bool,
    request_id: Option<&str>,
    caller: Caller,
) -> Result<axum::response::Response, OaiErrorResponse> {
    // A request carrying an image needs a vision-capable peer. Prefer peers
    // whose matching model advertises vision; the mesh falls back to name-only
    // matches when none do (older peers / unpopulated metadata).
    let needs_vision = req.messages.iter().any(|m| {
        m.content
            .as_ref()
            .is_some_and(|c| !c.extract_images().is_empty())
    });
    let required_caps: &[&str] = if needs_vision {
        &[infermesh_core::capability::CAP_VISION]
    } else {
        &[]
    };
    let peers = mesh
        .find_peers_for_model_with_caps(&req.model, required_caps)
        .await;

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

        match try_mesh_chat_peer(mesh, peer, req, stream, request_id, caller.clone()).await {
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

/// Attempt a single mesh chat request to one peer.
async fn try_mesh_chat_peer(
    mesh: &Arc<Mesh>,
    peer: &infermesh_net::mesh::ConnectedPeer,
    req: &ChatCompletionRequest,
    stream: bool,
    request_id: Option<&str>,
    caller: Caller,
) -> Result<axum::response::Response, OaiErrorResponse> {
    let ollama_req = chat_request_to_ollama(req, stream);
    let body = serde_json::to_vec(&ollama_req).map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to serialize request: {e}"),
            "internal_error",
            None,
        )
    })?;

    let mut header = mesh.signed_relay_header(RelayMethod::Chat, stream, &body);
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

    let id = chat_completion_id();
    let created = now_unix();
    let model = req.model.clone();
    let include_usage = req
        .stream_options
        .as_ref()
        .and_then(|o| o.include_usage)
        .unwrap_or(false);

    if stream {
        // #89: read the first chunk from the peer BEFORE committing to a
        // streaming response. A peer that opens the relay stream but yields
        // nothing -- a dropped stream, or a dead peer (bounded by the QUIC
        // idle timeout) -- becomes a failover-able Err here instead of a
        // broken SSE stream handed to the client that can no longer fail over.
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
            // Seed with the first chunk already read, which confirmed the peer
            // is responding; process it before reading any more.
            buffer.extend_from_slice(&seed);
            let mut raw_buf = vec![0u8; 8192];
            let mut role_emitted = false;
            // The requested name until the peer's first chunk names the model
            // it resolved to; see the local streaming path.
            let mut model = model;

            loop {
                // Drain complete lines currently buffered (the seed on the
                // first pass, leftovers on later passes) before reading more.
                while let Some(line) = pop_ndjson_line(&mut buffer) {
                    let ollama_chunk: OllamaChatResponse =
                        match serde_json::from_str(&line) {
                            Ok(c) => c,
                            Err(_) => continue,
                        };
                    adopt_resolved_model(&mut model, &ollama_chunk.model);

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
                        caller.record(
                            ollama_chunk.prompt_eval_count.unwrap_or(0),
                            ollama_chunk.eval_count.unwrap_or(0),
                        );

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

        let ollama_resp: OllamaChatResponse = serde_json::from_slice(&data).map_err(|e| {
            oai_error(
                StatusCode::BAD_GATEWAY,
                format!("Invalid peer response: {e}"),
                "mesh_error",
                None,
            )
        })?;

        let response = ollama_chat_to_openai(&ollama_resp, &id, created);
        caller.record(
            response.usage.prompt_tokens,
            response.usage.completion_tokens,
        );
        Ok(Json(response).into_response())
    }
}

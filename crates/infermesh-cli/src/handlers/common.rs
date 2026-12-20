use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use bytes::BytesMut;
use infermesh_core::openai_types::{ErrorBody, ErrorResponse};

pub type OaiErrorResponse = (StatusCode, Json<ErrorResponse>);

/// Build an OpenAI-format error response. The single helper replaces the
/// repeated `(status, Json(ErrorResponse { error: ErrorBody { ... } }))`
/// boilerplate scattered through every handler.
pub fn oai_error(
    status: StatusCode,
    message: impl Into<String>,
    error_type: &'static str,
    code: Option<&'static str>,
) -> OaiErrorResponse {
    (
        status,
        Json(ErrorResponse {
            error: ErrorBody {
                message: message.into(),
                r#type: error_type.to_string(),
                code: code.map(|s| s.to_string()),
            },
        }),
    )
}

/// Error type the mesh fallback returns when no peer serves or can reach the
/// requested model. Shared so [`after_mesh_fallback`] recognizes exactly the
/// error the handlers produce.
pub const MODEL_NOT_FOUND: &str = "model_not_found";

/// Decide what the caller sees after the local backend failed and the mesh
/// was tried instead.
///
/// The mesh result normally stands: a success is a success, and a peer's
/// failure is the most recent thing that went wrong. The exception is the
/// mesh having had nobody to ask. That comes back as 404 `model_not_found`,
/// which is only true if the local backend also said the model is missing.
/// When the local backend has the model and failed to run it (out of memory,
/// a crashed runner, an unreachable server), reporting "not found" sends the
/// caller to pull a model they already have and hides the real failure, so
/// the local error is returned instead, with a note that the mesh was tried.
///
/// This also covers a node whose backend is unreachable being asked for a
/// model nobody serves. With the backend down the node cannot say the model
/// does not exist locally, so it reports what it knows: the backend did not
/// answer, and no peer has it.
pub fn after_mesh_fallback<T>(
    local_err: OaiErrorResponse,
    mesh_result: Result<T, OaiErrorResponse>,
) -> Result<T, OaiErrorResponse> {
    match mesh_result {
        Err(mesh_err)
            if mesh_err.0 == StatusCode::NOT_FOUND
                && mesh_err.1.error.r#type == MODEL_NOT_FOUND
                && local_err.0 != StatusCode::NOT_FOUND =>
        {
            let (status, mut body) = local_err;
            body.error
                .message
                .push_str("; no mesh peer serves this model either");
            Err((status, body))
        }
        other => other,
    }
}

/// Build the OpenAI-format error for a relay stream reset by `peer`.
///
/// `kind` is `None` when the stream failed without a recognized reset code,
/// which is the pre-#103 shape and now means either a genuinely unexpected
/// read error or a peer too old to send a code.
pub fn relay_reset_error(
    peer: &str,
    kind: Option<infermesh_net::relay::RelayResetKind>,
    detail: impl std::fmt::Display,
) -> OaiErrorResponse {
    use infermesh_net::relay::RelayResetKind;
    match kind {
        Some(RelayResetKind::Denied) => oai_error(
            StatusCode::FORBIDDEN,
            format!("Peer '{peer}' denied this request (trust policy)"),
            "permission_denied",
            None,
        ),
        Some(RelayResetKind::RateLimited) => oai_error(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Peer '{peer}' rate-limited this request"),
            "rate_limit_exceeded",
            None,
        ),
        // The peer was reachable; its own inference backend is what failed.
        // Saying so points the operator at the right machine instead of at
        // the wire, which a bare read error used to do.
        Some(RelayResetKind::UpstreamFailed) => oai_error(
            StatusCode::BAD_GATEWAY,
            format!("Peer '{peer}' could not serve this request: its backend failed"),
            "mesh_error",
            None,
        ),
        Some(RelayResetKind::BadRequest) => oai_error(
            StatusCode::BAD_GATEWAY,
            format!("Peer '{peer}' rejected this request as malformed or unsupported"),
            "mesh_error",
            None,
        ),
        // Named apart from a plain trust denial so the operator learns which
        // permission is missing and where to add it.
        Some(RelayResetKind::PullNotPermitted) => oai_error(
            StatusCode::FORBIDDEN,
            format!(
                "Peer '{peer}' does not permit this node to pull that model onto it. \
                 Pulling needs a trust grant on that node for this node's key that \
                 sets allow_pull and covers the model"
            ),
            "permission_denied",
            Some("pull_not_permitted"),
        ),
        Some(RelayResetKind::TargetUnreachable) => oai_error(
            StatusCode::BAD_GATEWAY,
            format!("Peer '{peer}' could not pass the request on to the node it names"),
            "mesh_error",
            Some("target_unreachable"),
        ),
        None => oai_error(
            StatusCode::BAD_GATEWAY,
            format!("Error reading response from peer '{peer}': {detail}"),
            "mesh_error",
            None,
        ),
    }
}

/// Translate a quinn `ReadToEndError` (the variant used by non-streaming
/// embed / chat / completions handlers) into an OpenAI-format error.
pub fn map_relay_read_to_end_error(
    peer: &str,
    e: &infermesh_net::relay::ReadToEndError,
) -> OaiErrorResponse {
    relay_reset_error(peer, infermesh_net::relay::classify_read_to_end_error(e), e)
}

/// Translate a quinn `ReadError` (the variant used when reading a streamed
/// relay response chunk-by-chunk). The streaming twin of
/// [`map_relay_read_to_end_error`].
pub fn map_relay_read_error(peer: &str, e: &infermesh_net::relay::ReadError) -> OaiErrorResponse {
    relay_reset_error(peer, infermesh_net::relay::classify_read_error(e), e)
}

/// Classify a caller-side relay error's HTTP status into a metrics outcome
/// label for `infermesh_mesh_peer_relay_total`. Mirrors the status codes
/// `map_relay_read_to_end_error` produces: 403 -> denied, 429 ->
/// rate_limited, everything else -> failure. A peer that times out is a
/// failure too: the relay reports it as 502, not as a status of its own.
pub fn relay_outcome(status: StatusCode) -> &'static str {
    match status {
        StatusCode::FORBIDDEN => "denied",
        StatusCode::TOO_MANY_REQUESTS => "rate_limited",
        _ => "failure",
    }
}

/// Reject a model name that is missing or blank.
///
/// Without this the request falls through to routing and comes back as
/// `404 model_not_found`, which sends the caller looking at the model catalog
/// when the real problem is that their request never named a model.
pub fn validate_model(model: &str) -> Result<(), OaiErrorResponse> {
    if model.trim().is_empty() {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "model must not be empty",
            "invalid_request_error",
            Some("missing_required_parameter"),
        ));
    }
    Ok(())
}

/// Reject embedding input that has nothing in it to embed.
///
/// `null`, an empty string, an empty array, and an array holding an empty
/// string were all forwarded, costing a backend call and returning a vector
/// for nothing. The chat and completion handlers already refuse the
/// equivalent requests; this is the same guard for embeddings.
///
/// Only emptiness is judged. Any other shape is left for the backend to
/// accept or refuse, since what counts as valid input beyond a string or a
/// list of strings (token arrays, for one) differs between backends.
pub fn validate_embedding_input(input: &serde_json::Value) -> Result<(), OaiErrorResponse> {
    use serde_json::Value;
    let problem = match input {
        Value::Null => Some("input must not be null"),
        Value::String(s) if s.is_empty() => Some("input must not be an empty string"),
        Value::Array(items) if items.is_empty() => Some("input must not be an empty array"),
        Value::Array(items)
            if items
                .iter()
                .any(|i| matches!(i, Value::String(s) if s.is_empty()) || i.is_null()) =>
        {
            Some("input must not contain an empty or null entry")
        }
        _ => None,
    };
    match problem {
        Some(message) => Err(oai_error(
            StatusCode::BAD_REQUEST,
            message,
            "invalid_request_error",
            Some("invalid_value"),
        )),
        None => Ok(()),
    }
}

/// The sampling parameters a chat or completion request can carry.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sampling {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub presence_penalty: Option<f64>,
    pub frequency_penalty: Option<f64>,
    pub max_tokens: Option<u32>,
}

/// Reject sampling parameters outside the ranges the OpenAI API documents.
///
/// These are forwarded to the backend, so an out-of-range value is not just a
/// status-code difference from OpenAI: a negative temperature reaches real
/// inference, and a `frequency_penalty` of 99 reaches an Ollama backend as a
/// `repeat_penalty` of 100. NaN fails every range check, which is what we
/// want.
///
/// All of them are checked here, in one place. Checking some and not others
/// is worse than checking none: a caller who sees `temperature: 9` refused
/// reasonably concludes the rest are validated too.
pub fn validate_sampling(s: Sampling) -> Result<(), OaiErrorResponse> {
    let ranged: [(&str, Option<f64>, f64, f64); 4] = [
        ("temperature", s.temperature, 0.0, 2.0),
        ("top_p", s.top_p, 0.0, 1.0),
        ("presence_penalty", s.presence_penalty, -2.0, 2.0),
        ("frequency_penalty", s.frequency_penalty, -2.0, 2.0),
    ];
    for (name, value, lo, hi) in ranged {
        if let Some(v) = value
            && !(lo..=hi).contains(&v)
        {
            return Err(oai_error(
                StatusCode::BAD_REQUEST,
                format!("{name} must be between {lo} and {hi}, got {v}"),
                "invalid_request_error",
                Some("invalid_value"),
            ));
        }
    }
    // Zero is refused, not forwarded. What a backend does with a limit of
    // zero is its own business (some treat it as "no limit"), so the proxy
    // cannot promise it is honoured, and answering 200 with a full completion
    // would report a limit as applied that was ignored.
    if s.max_tokens == Some(0) {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "max_tokens must be at least 1, got 0",
            "invalid_request_error",
            Some("invalid_value"),
        ));
    }
    Ok(())
}

/// Generate a unique chat completion id matching OpenAI's `chatcmpl-...`
/// shape.
pub fn chat_completion_id() -> String {
    format!("chatcmpl-{}", uuid::Uuid::new_v4().simple())
}

/// Generate a unique text completion id matching OpenAI's `cmpl-...` shape.
pub fn text_completion_id() -> String {
    format!("cmpl-{}", uuid::Uuid::new_v4().simple())
}

/// Current Unix timestamp in seconds. Used for `created` fields on responses.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Pull the per-request id out of the inbound HTTP headers (set by the
/// request_id middleware). Handlers use this to stamp the id onto relay
/// requests so the responder logs join the same trace context.
pub fn extract_request_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// Drain the next complete NDJSON line from `buffer`, skipping empty lines
/// and lines that are not valid UTF-8. Returns None when the buffer does
/// not yet contain a full line (`\n` not found).
///
/// All four streaming SSE paths (local chat, mesh chat, local completions,
/// mesh completions) used to inline this exact loop; centralizing it keeps
/// the per-line cost at the BytesMut::split_to fast path and removes the
/// risk of one path drifting out of sync with the others on edge cases.
/// Switch a streamed response's `model` to the name the backend reports.
///
/// A caller may name a model without its tag (`mistral`) and be served by
/// `mistral:latest`. The non-streaming path returns the backend's name, so
/// the streaming paths adopt it too as soon as a chunk carries one, and a
/// client sees a single name for a model however it asked. A backend that
/// sends no name leaves the requested one in place.
pub fn adopt_resolved_model(model: &mut String, from_backend: &str) {
    if !from_backend.is_empty() && model != from_backend {
        *model = from_backend.to_string();
    }
}

/// The name to file a routing decision under: the one the chosen peer
/// advertises for the requested model.
///
/// The decision is recorded before any response exists, when only the
/// requested name is known. Recording that verbatim split one model across
/// two rows of the routing log depending on whether the caller typed the tag.
/// The peer's advertisement already holds the resolved name, and routing
/// matched against it to pick the peer, so the same match recovers it here.
/// Falls back to the requested name when nothing matches, which should not
/// happen for a peer routing just selected.
pub fn route_model_name(
    capabilities: &infermesh_core::capability::CapabilityMessage,
    requested: &str,
) -> String {
    use infermesh_core::translate::models_match;
    capabilities
        .models
        .iter()
        .map(|m| m.name.as_str())
        .chain(capabilities.reachable.iter().map(|m| m.name.as_str()))
        .find(|name| models_match(name, requested))
        .unwrap_or(requested)
        .to_string()
}

pub fn pop_ndjson_line(buffer: &mut BytesMut) -> Option<String> {
    loop {
        let pos = buffer.iter().position(|&b| b == b'\n')?;
        let line_bytes = buffer.split_to(pos + 1);
        match std::str::from_utf8(&line_bytes[..pos]) {
            Ok(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
            Err(_) => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_model_name_follows_the_backend_and_survives_its_silence() {
        let mut model = "mistral".to_string();
        adopt_resolved_model(&mut model, "");
        assert_eq!(model, "mistral", "no name from the backend keeps ours");
        adopt_resolved_model(&mut model, "mistral:latest");
        assert_eq!(model, "mistral:latest");
        adopt_resolved_model(&mut model, "");
        assert_eq!(model, "mistral:latest", "a later empty name is not a reset");
    }

    #[test]
    fn a_route_is_filed_under_the_name_the_peer_advertises() {
        use infermesh_core::capability::{CapabilityMessage, ModelCapability, ReachableModel};
        let caps = CapabilityMessage {
            kind: "capability".to_string(),
            node_name: "node-b".to_string(),
            models: vec![ModelCapability {
                name: "mistral:latest".to_string(),
                ..Default::default()
            }],
            accepting_requests: true,
            version: infermesh_core::capability::PROTOCOL_VERSION,
            listen_port: None,
            reachable: vec![ReachableModel {
                name: "gamma:latest".to_string(),
                via: "node-c".to_string(),
                hops: 1,
            }],
            resources: None,
            neighbors: Vec::new(),
        };
        // With or without the tag, one name.
        assert_eq!(route_model_name(&caps, "mistral"), "mistral:latest");
        assert_eq!(route_model_name(&caps, "mistral:latest"), "mistral:latest");
        // A model the peer only forwards to is named the same way.
        assert_eq!(route_model_name(&caps, "gamma"), "gamma:latest");
        // Nothing to match against: keep what the caller sent.
        assert_eq!(route_model_name(&caps, "unknown"), "unknown");
    }

    #[test]
    fn pop_ndjson_line_yields_one_line_at_a_time() {
        let mut buf = BytesMut::from(&b"first\nsecond\n"[..]);
        assert_eq!(pop_ndjson_line(&mut buf).as_deref(), Some("first"));
        assert_eq!(pop_ndjson_line(&mut buf).as_deref(), Some("second"));
        assert_eq!(pop_ndjson_line(&mut buf), None);
    }

    #[test]
    fn pop_ndjson_line_returns_none_without_terminator() {
        let mut buf = BytesMut::from(&b"partial"[..]);
        assert_eq!(pop_ndjson_line(&mut buf), None);
        // Buffer is not consumed when no full line is present.
        assert_eq!(buf.as_ref(), b"partial");
    }

    #[test]
    fn pop_ndjson_line_skips_empty_and_whitespace_lines() {
        let mut buf = BytesMut::from(&b"\n   \nuseful\n"[..]);
        assert_eq!(pop_ndjson_line(&mut buf).as_deref(), Some("useful"));
        assert_eq!(pop_ndjson_line(&mut buf), None);
    }

    #[test]
    fn pop_ndjson_line_drops_invalid_utf8_lines() {
        // \xFF is not valid UTF-8 anywhere.
        let mut buf = BytesMut::from(&b"\xFFbad\nok\n"[..]);
        assert_eq!(pop_ndjson_line(&mut buf).as_deref(), Some("ok"));
    }

    #[test]
    fn validate_model_rejects_missing_and_blank() {
        assert!(validate_model("llama3.2").is_ok());
        assert!(
            validate_model(" spaced-name ").is_ok(),
            "trim is only a test"
        );
        for bad in ["", " ", "   ", "\t", "\n"] {
            let err = validate_model(bad).expect_err("blank model must be refused");
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "input {bad:?}");
        }
    }

    #[test]
    fn validate_sampling_accepts_documented_ranges() {
        assert!(validate_sampling(Sampling::default()).is_ok());
        // Both ends of every range are valid.
        for (t, p, pen, max) in [(0.0, 0.0, -2.0, 1), (2.0, 1.0, 2.0, u32::MAX)] {
            assert!(
                validate_sampling(Sampling {
                    temperature: Some(t),
                    top_p: Some(p),
                    presence_penalty: Some(pen),
                    frequency_penalty: Some(pen),
                    max_tokens: Some(max),
                })
                .is_ok(),
                "{t} {p} {pen} {max}"
            );
        }
    }

    #[test]
    fn validate_sampling_rejects_out_of_range() {
        fn rejected(s: Sampling, field: &str) {
            let err = validate_sampling(s).expect_err(field);
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "{field}");
            assert_eq!(err.1.error.code.as_deref(), Some("invalid_value"));
            assert!(
                err.1.error.message.starts_with(field),
                "message should name {field}: {}",
                err.1.error.message
            );
        }
        // A negative temperature previously reached the backend untouched.
        for t in [-100.0, -0.001, 2.001, f64::INFINITY, f64::NAN] {
            rejected(
                Sampling {
                    temperature: Some(t),
                    ..Default::default()
                },
                "temperature",
            );
        }
        for p in [-0.1, 1.5, f64::NEG_INFINITY, f64::NAN] {
            rejected(
                Sampling {
                    top_p: Some(p),
                    ..Default::default()
                },
                "top_p",
            );
        }
        // The two penalties were forwarded unchecked while temperature was
        // refused (#115).
        for v in [99.0, -50.0, 2.001, -2.001, f64::NAN] {
            rejected(
                Sampling {
                    presence_penalty: Some(v),
                    ..Default::default()
                },
                "presence_penalty",
            );
            rejected(
                Sampling {
                    frequency_penalty: Some(v),
                    ..Default::default()
                },
                "frequency_penalty",
            );
        }
    }

    #[test]
    fn embedding_input_with_nothing_to_embed_is_refused() {
        use serde_json::json;
        for bad in [
            json!(null),
            json!(""),
            json!([]),
            json!(["a", ""]),
            json!(["a", null]),
        ] {
            let err = validate_embedding_input(&bad).expect_err("must be refused");
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "{bad}");
            assert!(err.1.error.message.starts_with("input"), "{bad}");
        }
        // Whitespace is content as far as an embedding model is concerned,
        // and other shapes are the backend's call.
        for ok in [
            json!("a"),
            json!(" "),
            json!(["a", "b"]),
            json!([[1, 2, 3]]),
        ] {
            assert!(validate_embedding_input(&ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn validate_sampling_rejects_a_zero_token_limit() {
        let err = validate_sampling(Sampling {
            max_tokens: Some(0),
            ..Default::default()
        })
        .expect_err("a limit of zero cannot be honoured");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert_eq!(err.1.error.message, "max_tokens must be at least 1, got 0");
    }

    #[test]
    fn fallback_keeps_the_local_failure_when_the_mesh_had_nobody_to_ask() {
        let local = oai_error(
            StatusCode::BAD_GATEWAY,
            "CUDA out of memory",
            "upstream_error",
            None,
        );
        let mesh: Result<(), _> = Err(oai_error(
            StatusCode::NOT_FOUND,
            "not available locally or on mesh",
            MODEL_NOT_FOUND,
            None,
        ));
        let err = after_mesh_fallback(local, mesh).unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert_eq!(err.1.error.r#type, "upstream_error");
        assert_eq!(
            err.1.error.message,
            "CUDA out of memory; no mesh peer serves this model either"
        );
    }

    #[test]
    fn fallback_reports_not_found_when_local_also_lacked_the_model() {
        let local = oai_error(StatusCode::NOT_FOUND, "not pulled", "upstream_error", None);
        let mesh: Result<(), _> = Err(oai_error(
            StatusCode::NOT_FOUND,
            "not available locally or on mesh",
            MODEL_NOT_FOUND,
            None,
        ));
        let err = after_mesh_fallback(local, mesh).unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
        assert_eq!(err.1.error.r#type, MODEL_NOT_FOUND);
    }

    #[test]
    fn fallback_lets_a_peer_result_stand() {
        let local = || {
            oai_error(
                StatusCode::BAD_GATEWAY,
                "local down",
                "upstream_error",
                None,
            )
        };
        // A peer that served the request wins outright.
        assert_eq!(after_mesh_fallback(local(), Ok(7)).unwrap(), 7);
        // A peer that was tried and failed is the more recent failure. This
        // includes a peer's own 404 of another type, which is not the
        // "nobody to ask" case.
        for (status, kind) in [
            (StatusCode::BAD_GATEWAY, "mesh_error"),
            (StatusCode::FORBIDDEN, "permission_denied"),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limit_exceeded"),
            (StatusCode::NOT_FOUND, "mesh_error"),
        ] {
            let mesh: Result<(), _> = Err(oai_error(status, "from peer", kind, None));
            let err = after_mesh_fallback(local(), mesh).unwrap_err();
            assert_eq!(err.0, status);
            assert_eq!(err.1.error.message, "from peer");
        }
    }

    #[test]
    fn relay_outcome_maps_denial_statuses() {
        assert_eq!(relay_outcome(StatusCode::FORBIDDEN), "denied");
        assert_eq!(relay_outcome(StatusCode::TOO_MANY_REQUESTS), "rate_limited");
        // No relay path produces 504, so it has no label of its own.
        assert_eq!(relay_outcome(StatusCode::GATEWAY_TIMEOUT), "failure");
        assert_eq!(relay_outcome(StatusCode::BAD_GATEWAY), "failure");
        assert_eq!(relay_outcome(StatusCode::INTERNAL_SERVER_ERROR), "failure");
    }
}

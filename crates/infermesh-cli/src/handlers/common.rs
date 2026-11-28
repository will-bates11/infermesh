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
/// rate_limited, 504 -> timeout, everything else -> failure.
pub fn relay_outcome(status: StatusCode) -> &'static str {
    match status {
        StatusCode::FORBIDDEN => "denied",
        StatusCode::TOO_MANY_REQUESTS => "rate_limited",
        StatusCode::GATEWAY_TIMEOUT => "timeout",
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

/// Reject sampling parameters outside the ranges the OpenAI API documents.
///
/// These are forwarded to the backend, so an out-of-range value is not just a
/// status-code difference from OpenAI: a negative temperature reaches real
/// inference. NaN fails the range check too, which is what we want.
pub fn validate_sampling(
    temperature: Option<f64>,
    top_p: Option<f64>,
) -> Result<(), OaiErrorResponse> {
    if let Some(t) = temperature
        && !(0.0..=2.0).contains(&t)
    {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            format!("temperature must be between 0 and 2, got {t}"),
            "invalid_request_error",
            Some("invalid_value"),
        ));
    }
    if let Some(p) = top_p
        && !(0.0..=1.0).contains(&p)
    {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            format!("top_p must be between 0 and 1, got {p}"),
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
        assert!(validate_sampling(None, None).is_ok());
        assert!(validate_sampling(Some(0.0), Some(0.0)).is_ok());
        assert!(validate_sampling(Some(2.0), Some(1.0)).is_ok());
        assert!(validate_sampling(Some(0.7), Some(0.9)).is_ok());
    }

    #[test]
    fn validate_sampling_rejects_out_of_range() {
        // A negative temperature previously reached the backend untouched.
        for t in [-100.0, -0.001, 2.001, f64::INFINITY, f64::NAN] {
            let err = validate_sampling(Some(t), None).expect_err("temperature {t} must fail");
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "temperature {t}");
        }
        for p in [-0.1, 1.5, f64::NEG_INFINITY, f64::NAN] {
            let err = validate_sampling(None, Some(p)).expect_err("top_p must fail");
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "top_p {p}");
        }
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
        assert_eq!(relay_outcome(StatusCode::GATEWAY_TIMEOUT), "timeout");
        assert_eq!(relay_outcome(StatusCode::BAD_GATEWAY), "failure");
        assert_eq!(relay_outcome(StatusCode::INTERNAL_SERVER_ERROR), "failure");
    }
}

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use bytes::BytesMut;
use meshgpu_core::openai_types::{ErrorBody, ErrorResponse};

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

/// Build the OpenAI-format error for a relay stream reset by `peer`.
///
/// `kind` is `None` when the stream failed without a recognized reset code,
/// which is the pre-#103 shape and now means either a genuinely unexpected
/// read error or a peer too old to send a code.
pub fn relay_reset_error(
    peer: &str,
    kind: Option<meshgpu_net::relay::RelayResetKind>,
    detail: impl std::fmt::Display,
) -> OaiErrorResponse {
    use meshgpu_net::relay::RelayResetKind;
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
    e: &meshgpu_net::relay::ReadToEndError,
) -> OaiErrorResponse {
    relay_reset_error(peer, meshgpu_net::relay::classify_read_to_end_error(e), e)
}

/// Translate a quinn `ReadError` (the variant used when reading a streamed
/// relay response chunk-by-chunk). The streaming twin of
/// [`map_relay_read_to_end_error`].
pub fn map_relay_read_error(peer: &str, e: &meshgpu_net::relay::ReadError) -> OaiErrorResponse {
    relay_reset_error(peer, meshgpu_net::relay::classify_read_error(e), e)
}

/// Classify a caller-side relay error's HTTP status into a metrics outcome
/// label for `meshgpu_mesh_peer_relay_total`. Mirrors the status codes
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
    fn relay_outcome_maps_denial_statuses() {
        assert_eq!(relay_outcome(StatusCode::FORBIDDEN), "denied");
        assert_eq!(relay_outcome(StatusCode::TOO_MANY_REQUESTS), "rate_limited");
        assert_eq!(relay_outcome(StatusCode::GATEWAY_TIMEOUT), "timeout");
        assert_eq!(relay_outcome(StatusCode::BAD_GATEWAY), "failure");
        assert_eq!(relay_outcome(StatusCode::INTERNAL_SERVER_ERROR), "failure");
    }
}

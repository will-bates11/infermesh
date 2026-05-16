use axum::Json;
use axum::http::StatusCode;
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

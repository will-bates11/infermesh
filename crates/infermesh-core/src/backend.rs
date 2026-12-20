//! Inference backend abstraction.
//!
//! InferMesh started life as an Ollama-specific proxy. To support
//! llama.cpp's HTTP server, vLLM, and other OpenAI-compatible inference
//! servers without rewriting the request handlers and the relay, all
//! "talk to a local inference server" calls now go through this trait.
//!
//! Two implementations ship today:
//!
//!   * `OllamaBackend`: talks Ollama's native protocol at /api/chat,
//!     /api/generate, /api/embed, /api/tags. This is the historical
//!     code path; behavior is preserved bit-for-bit.
//!
//!   * `OpenAiBackend`: talks any OpenAI-compatible HTTP server
//!     (llama.cpp's `llama-server`, vLLM, mlx-lm.server, LiteLLM, etc).
//!     Translates the in-memory Ollama-flavored request types to OpenAI
//!     chat/completions/embeddings calls on the way out and translates
//!     the responses back so the rest of the codebase keeps speaking
//!     Ollama-format NDJSON internally. The translation has a per-call
//!     cost but no architectural surgery is needed downstream.
//!
//! Both implementations return a `BackendStream` of NDJSON bytes for
//! streaming endpoints so the existing line-buffered SSE handlers in
//! infermesh-cli work unchanged.

use crate::ollama_types::{
    OllamaChatRequest, OllamaEmbedRequest, OllamaEmbedResponse, OllamaGenerateRequest,
    OllamaTagsResponse,
};
use async_trait::async_trait;
use bytes::Bytes;
use futures_core::stream::BoxStream;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum BackendError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("backend error: {status} {body}")]
    Api { status: u16, body: String },
    #[error("backend does not support this operation: {0}")]
    Unsupported(&'static str),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    /// The HTTP client itself could not be set up. Not a failed request: no
    /// request was made. Carries a message written for an operator.
    #[error("{0}")]
    Client(String),
}

/// Build an HTTP client, turning a failure into something an operator can
/// act on.
///
/// Building a client loads the system's root certificates, and fails if
/// there are none. That is a property of the machine, not a bug in the
/// caller, and it is the usual state of a minimal container image. It used to
/// be an `expect`, so a daemon on such a system died with a panic and a
/// source location, before serving anything and even when its backend was
/// plain `http://`.
pub fn build_http_client(builder: reqwest::ClientBuilder) -> Result<reqwest::Client, BackendError> {
    builder.build().map_err(|e| {
        // reqwest reports the cause through the error's source chain; its own
        // Display says only that building failed.
        let mut detail = e.to_string();
        let mut source = std::error::Error::source(&e);
        while let Some(inner) = source {
            detail.push_str(": ");
            detail.push_str(&inner.to_string());
            source = inner.source();
        }
        BackendError::Client(client_setup_message(&detail))
    })
}

/// The operator-facing message for an HTTP client that could not be built.
/// `detail` is the underlying error with its causes.
fn client_setup_message(detail: &str) -> String {
    let hint = if detail.to_ascii_lowercase().contains("certificate") {
        " This system appears to have no CA certificates. Install your distribution's CA \
         bundle (the `ca-certificates` package on Debian, Ubuntu and Alpine), or point \
         SSL_CERT_FILE at one."
    } else {
        ""
    };
    format!("could not set up the HTTP client: {detail}.{hint}")
}

impl BackendError {
    /// True when the backend reported the model as not found. Handlers
    /// use this to decide whether to fall back to mesh peers.
    pub fn is_model_not_found(&self) -> bool {
        matches!(self, BackendError::Api { status: 404, .. })
    }

    /// True when no connection to the backend could be made at all: nothing
    /// listening, or a node run without a backend. The request never reached
    /// a model, so handing it to a peer cannot run it twice. A backend that
    /// was reached and then failed is not this.
    pub fn is_unreachable(&self) -> bool {
        matches!(self, BackendError::Http(e) if e.is_connect())
    }
}

/// Newline-delimited JSON bytes stream returned from streaming endpoints.
/// One `Bytes` chunk may contain zero or more complete NDJSON lines;
/// callers buffer until they see `\n` exactly like they always have.
pub type BackendStream = BoxStream<'static, Result<Bytes, std::io::Error>>;

#[async_trait]
pub trait Backend: Send + Sync + 'static {
    /// Identifier for logs / Prometheus labels. One of "ollama",
    /// "openai", or future names.
    fn kind(&self) -> &'static str;

    /// Return the list of models the backend is currently serving. The
    /// shape is the Ollama tags response so existing translation
    /// (`ollama_models_to_openai`) is reused; OpenAI-compatible backends
    /// translate their /v1/models output into this shape on the way out.
    async fn list_models(&self) -> Result<OllamaTagsResponse, BackendError>;

    /// Send a chat request. The returned stream yields newline-delimited
    /// OllamaChatResponse JSON. For non-streaming requests, the stream
    /// yields exactly one line.
    async fn chat(&self, req: &OllamaChatRequest) -> Result<BackendStream, BackendError>;

    /// Send a text-completion request. Returns NDJSON of
    /// OllamaGenerateResponse, same shape rules as chat().
    async fn generate(&self, req: &OllamaGenerateRequest) -> Result<BackendStream, BackendError>;

    /// Embeddings are non-streaming; return the parsed response.
    async fn embed(&self, req: &OllamaEmbedRequest) -> Result<OllamaEmbedResponse, BackendError>;

    /// The model's maximum context window in tokens, if the backend reports
    /// it. Ollama exposes it via `/api/show`; OpenAI-compatible servers
    /// generally do not, so the default returns `None`. Implementations are
    /// expected to cache the result rather than probe on every call.
    async fn context_length(&self, model: &str) -> Option<u32> {
        let _ = model;
        None
    }

    /// Models the backend currently holds in memory, and how much of each is
    /// on an accelerator. Ollama exposes this via `/api/ps`; OpenAI-compatible
    /// servers have no equivalent, so the default returns `None`.
    ///
    /// `None` means "cannot tell", which routing must not confuse with "nothing
    /// loaded". Called on the capability refresh tick rather than per request:
    /// residency changes on its own as models expire, so it is polled, but not
    /// often enough to sit on the request path.
    async fn loaded_models(&self) -> Option<crate::capability::PeerResources> {
        None
    }

    /// Provision a model on this backend, downloading it if necessary. Ollama
    /// supports this via `POST /api/pull`, which streams NDJSON progress
    /// lines (`{"status": ...}`, `{"total": ..., "completed": ...}`); the
    /// returned stream yields that progress verbatim so a caller can display
    /// it. Backends that cannot provision models (OpenAI-compatible servers
    /// front a fixed model set) return `Unsupported`. The default returns
    /// `Unsupported` so backends opt in.
    async fn pull(&self, model: &str) -> Result<BackendStream, BackendError> {
        let _ = model;
        Err(BackendError::Unsupported("model pull"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_ca_store_is_explained_with_the_remedy() {
        // The text reqwest reports on a system with no root certificates.
        let msg =
            client_setup_message("builder error: No CA certificates were loaded from the system");
        assert!(msg.contains("No CA certificates were loaded"), "{msg}");
        assert!(msg.contains("ca-certificates"), "{msg}");
        assert!(msg.contains("SSL_CERT_FILE"), "{msg}");
    }

    #[test]
    fn other_client_failures_are_not_blamed_on_certificates() {
        let msg = client_setup_message("builder error: invalid proxy URL");
        assert!(msg.contains("invalid proxy URL"), "{msg}");
        assert!(!msg.contains("ca-certificates"), "{msg}");
    }

    #[test]
    fn a_client_builds_on_a_normal_system() {
        // The fallible constructors must not have changed the ordinary case.
        build_http_client(reqwest::Client::builder()).expect("this machine has a CA store");
    }
}

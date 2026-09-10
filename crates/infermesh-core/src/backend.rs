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
}

impl BackendError {
    /// True when the backend reported the model as not found. Handlers
    /// use this to decide whether to fall back to mesh peers.
    pub fn is_model_not_found(&self) -> bool {
        matches!(self, BackendError::Api { status: 404, .. })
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

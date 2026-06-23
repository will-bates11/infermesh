//! Ollama backend: native /api/* calls.
//!
//! This is the original code path, hoisted behind the Backend trait so
//! other backends can be drop-in. Behavior is preserved 1:1 with the
//! pre-Phase-B implementation; only the public-facing return type for
//! chat() and generate() changed from `reqwest::Response` to a
//! `BackendStream` of bytes (which is what every caller actually needed).

use crate::backend::{Backend, BackendError, BackendStream};
use crate::ollama_types::{
    OllamaChatRequest, OllamaEmbedRequest, OllamaEmbedResponse, OllamaGenerateRequest,
    OllamaTagsResponse,
};
use async_trait::async_trait;
use reqwest::Client;
use std::time::Duration;
use tokio_stream::StreamExt;

/// Connect-phase timeout for backend HTTP calls. Bounds how long we wait to
/// establish a connection, independent of how long an in-flight generation
/// is then allowed to stream.
const CONNECT_TIMEOUT_SECS: u64 = 30;

#[derive(Clone)]
pub struct OllamaBackend {
    client: Client,
    base_url: String,
    /// Total-deadline applied (per request) to the quick metadata calls
    /// (`list_models`, `embed`). Inference calls deliberately omit it.
    timeout_secs: u64,
}

impl OllamaBackend {
    pub fn new(base_url: &str) -> Self {
        Self::with_timeout(base_url, 300)
    }

    pub fn with_timeout(base_url: &str, timeout_secs: u64) -> Self {
        // Inference calls (chat/generate) stream for an unbounded total
        // time, so the client carries no total `.timeout()` (that deadline
        // spans the whole streamed body and would abort long generations
        // mid-stream). Instead it uses a connect timeout plus a per-read
        // idle timeout that only fires when the backend goes silent for
        // `timeout_secs`. The quick metadata calls re-apply a total
        // deadline per request.
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .read_timeout(Duration::from_secs(timeout_secs))
            .build()
            .expect("failed to build HTTP client");
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            timeout_secs,
        }
    }

    async fn post_stream(
        &self,
        path: &str,
        body: &impl serde::Serialize,
    ) -> Result<BackendStream, BackendError> {
        let resp = self
            .client
            .post(format!("{}{}", self.base_url, path))
            .json(body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(BackendError::Api { status, body });
        }
        // Map reqwest's byte stream to std::io::Error so the BackendStream
        // alias has a single error type across implementations.
        let stream = resp
            .bytes_stream()
            .map(|item| item.map_err(std::io::Error::other));
        Ok(Box::pin(stream))
    }
}

#[async_trait]
impl Backend for OllamaBackend {
    fn kind(&self) -> &'static str {
        "ollama"
    }

    async fn list_models(&self) -> Result<OllamaTagsResponse, BackendError> {
        let resp = self
            .client
            .get(format!("{}/api/tags", self.base_url))
            .timeout(Duration::from_secs(self.timeout_secs))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(BackendError::Api { status, body });
        }
        Ok(resp.json().await?)
    }

    async fn chat(&self, req: &OllamaChatRequest) -> Result<BackendStream, BackendError> {
        self.post_stream("/api/chat", req).await
    }

    async fn generate(&self, req: &OllamaGenerateRequest) -> Result<BackendStream, BackendError> {
        self.post_stream("/api/generate", req).await
    }

    async fn embed(&self, req: &OllamaEmbedRequest) -> Result<OllamaEmbedResponse, BackendError> {
        let resp = self
            .client
            .post(format!("{}/api/embed", self.base_url))
            .timeout(Duration::from_secs(self.timeout_secs))
            .json(req)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(BackendError::Api { status, body });
        }
        Ok(resp.json().await?)
    }
}

//! Ollama backend: native /api/* calls.
//!
//! This is the original code path, hoisted behind the Backend trait so
//! other backends can be drop-in. Behavior is preserved 1:1 with the
//! pre-Phase-B implementation; only the public-facing return type for
//! chat() and generate() changed from `reqwest::Response` to a
//! `BackendStream` of bytes (which is what every caller actually needed).

use crate::backend::{Backend, BackendError, BackendStream};
use crate::capability::{LoadedModel, PeerResources};
use crate::ollama_types::{
    OllamaChatRequest, OllamaEmbedRequest, OllamaEmbedResponse, OllamaGenerateRequest,
    OllamaPsResponse, OllamaPullRequest, OllamaShowResponse, OllamaTagsResponse,
};
use async_trait::async_trait;
use reqwest::Client;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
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
    /// Cache of per-model context length, keyed by model name. Populated on
    /// first lookup (via `/api/show`) so the extra round-trip is paid once,
    /// not on every `/v1/models` request. Shared across clones via `Arc`.
    /// A present entry may hold `None` (fetched, but the model reports none).
    context_cache: Arc<Mutex<HashMap<String, Option<u32>>>>,
}

impl OllamaBackend {
    /// Fails only if the HTTP client cannot be built, which in practice means
    /// the system has no CA certificates. See
    /// [`crate::backend::build_http_client`].
    pub fn new(base_url: &str) -> Result<Self, crate::backend::BackendError> {
        Self::with_timeout(base_url, 300)
    }

    pub fn with_timeout(
        base_url: &str,
        timeout_secs: u64,
    ) -> Result<Self, crate::backend::BackendError> {
        // Inference calls (chat/generate) stream for an unbounded total
        // time, so the client carries no total `.timeout()` (that deadline
        // spans the whole streamed body and would abort long generations
        // mid-stream). Instead it uses a connect timeout plus a per-read
        // idle timeout that only fires when the backend goes silent for
        // `timeout_secs`. The quick metadata calls re-apply a total
        // deadline per request.
        let client = crate::backend::build_http_client(
            Client::builder()
                .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
                .read_timeout(Duration::from_secs(timeout_secs)),
        )?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            timeout_secs,
            context_cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Fetch a model's context length from `/api/show`. Returns `None` on any
    /// error or when the backend does not report it.
    async fn fetch_context_length(&self, model: &str) -> Option<u32> {
        let resp = self
            .client
            .post(format!("{}/api/show", self.base_url))
            .timeout(Duration::from_secs(self.timeout_secs))
            .json(&serde_json::json!({ "model": model }))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<OllamaShowResponse>()
            .await
            .ok()?
            .context_length()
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

    async fn context_length(&self, model: &str) -> Option<u32> {
        if let Some(cached) = self.context_cache.lock().unwrap().get(model).copied() {
            return cached;
        }
        let result = self.fetch_context_length(model).await;
        self.context_cache
            .lock()
            .unwrap()
            .insert(model.to_string(), result);
        result
    }

    /// Not cached, unlike `context_length`: residency is the value that
    /// changes on its own, as models load on demand and expire out of memory.
    /// A cached answer here would advertise a model as warm long after it was
    /// evicted, which is worse than not answering at all.
    async fn loaded_models(&self) -> Option<PeerResources> {
        let resp = self
            .client
            .get(format!("{}/api/ps", self.base_url))
            .timeout(Duration::from_secs(self.timeout_secs))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        // Every failure path returns None rather than an empty set: a backend
        // that is unreachable, too old to serve /api/ps, or answering with
        // something unparseable is not a backend with nothing loaded, and
        // advertising the latter would tell peers this node is cold for every
        // model it has.
        let ps = resp.json::<OllamaPsResponse>().await.ok()?;
        Some(PeerResources {
            loaded: ps
                .models
                .into_iter()
                .map(|m| LoadedModel {
                    name: m.name,
                    size_bytes: m.size,
                    vram_bytes: m.size_vram,
                })
                .collect(),
        })
    }

    async fn pull(&self, model: &str) -> Result<BackendStream, BackendError> {
        let req = OllamaPullRequest {
            model: model.to_string(),
            stream: true,
        };
        self.post_stream("/api/pull", &req).await
    }
}

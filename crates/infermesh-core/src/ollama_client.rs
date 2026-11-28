use crate::ollama_types::*;
use reqwest::Client;
use std::time::Duration;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum OllamaError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Ollama error: {status} {body}")]
    Api { status: u16, body: String },
}

#[derive(Clone)]
pub struct OllamaClient {
    client: Client,
    base_url: String,
}

impl OllamaClient {
    /// Fails only if the HTTP client cannot be built. See
    /// [`crate::backend::build_http_client`].
    pub fn new(base_url: &str) -> Result<Self, crate::backend::BackendError> {
        Self::with_timeout(base_url, 300)
    }

    pub fn with_timeout(
        base_url: &str,
        timeout_secs: u64,
    ) -> Result<Self, crate::backend::BackendError> {
        let client = crate::backend::build_http_client(
            Client::builder().timeout(Duration::from_secs(timeout_secs)),
        )?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
        })
    }

    pub async fn list_models(&self) -> Result<OllamaTagsResponse, OllamaError> {
        let resp = self
            .client
            .get(format!("{}/api/tags", self.base_url))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(OllamaError::Api { status, body });
        }
        Ok(resp.json().await?)
    }

    /// Models currently resident in memory, from `/api/ps`.
    ///
    /// Distinct from [`list_models`](Self::list_models): that reports what is
    /// pulled to disk, this reports what is loaded right now and how much of
    /// each sits on the accelerator.
    pub async fn ps(&self) -> Result<OllamaPsResponse, OllamaError> {
        let resp = self
            .client
            .get(format!("{}/api/ps", self.base_url))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(OllamaError::Api { status, body });
        }
        Ok(resp.json().await?)
    }

    pub async fn chat(&self, req: &OllamaChatRequest) -> Result<reqwest::Response, OllamaError> {
        let resp = self
            .client
            .post(format!("{}/api/chat", self.base_url))
            .json(req)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(OllamaError::Api { status, body });
        }
        Ok(resp)
    }

    pub async fn generate(
        &self,
        req: &OllamaGenerateRequest,
    ) -> Result<reqwest::Response, OllamaError> {
        let resp = self
            .client
            .post(format!("{}/api/generate", self.base_url))
            .json(req)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(OllamaError::Api { status, body });
        }
        Ok(resp)
    }

    pub async fn embed(
        &self,
        req: &OllamaEmbedRequest,
    ) -> Result<OllamaEmbedResponse, OllamaError> {
        let resp = self
            .client
            .post(format!("{}/api/embed", self.base_url))
            .json(req)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(OllamaError::Api { status, body });
        }
        Ok(resp.json().await?)
    }
}

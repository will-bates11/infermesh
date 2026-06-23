//! OpenAI-compatible HTTP backend.
//!
//! Talks /v1/chat/completions, /v1/completions, /v1/embeddings, and
//! /v1/models on any server that follows the OpenAI REST shape: vLLM,
//! llama.cpp's `llama-server`, mlx-lm.server, LiteLLM, LM Studio, and
//! (with a feature flag) Ollama itself.
//!
//! Internally the rest of MeshGPU still speaks Ollama-flavored types
//! (OllamaChatRequest etc.) because the proxy handlers and the relay
//! were written around them. This module is the translation seam: it
//! takes those Ollama shapes, converts to OpenAI request bodies,
//! sends them, and converts the response back into Ollama-format
//! NDJSON so the downstream line-buffered SSE handlers consume it
//! without modification.
//!
//! Performance: when an OpenAI-format client talks to an
//! OpenAI-compatible backend the request goes
//! OpenAI -> Ollama -> OpenAI -> server -> OpenAI -> Ollama -> OpenAI.
//! Two extra translations per request. Acceptable for v1; a future
//! pass can short-circuit when both sides are OpenAI.

use crate::backend::{Backend, BackendError, BackendStream};
use crate::ollama_types::{
    OllamaChatMessage, OllamaChatRequest, OllamaChatResponse, OllamaEmbedRequest,
    OllamaEmbedResponse, OllamaGenerateRequest, OllamaGenerateResponse, OllamaModel,
    OllamaModelDetails, OllamaTagsResponse,
};
use async_stream::stream;
use async_trait::async_trait;
use bytes::Bytes;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio_stream::StreamExt;

/// Connect-phase timeout for backend HTTP calls. Bounds how long we wait to
/// establish a connection, independent of how long an in-flight generation
/// is then allowed to stream.
const CONNECT_TIMEOUT_SECS: u64 = 30;

#[derive(Clone)]
pub struct OpenAiBackend {
    client: Client,
    base_url: String,
    /// Bearer token to send as `Authorization: Bearer ...`. Empty
    /// string means no auth header is sent, which is what local
    /// llama.cpp / vLLM / MLX servers normally want.
    api_key: String,
    /// Total-deadline applied (per request) to the quick metadata calls
    /// (`list_models`, `embed`). Inference calls deliberately omit it.
    timeout_secs: u64,
}

impl OpenAiBackend {
    pub fn new(base_url: &str) -> Self {
        Self::with_timeout(base_url, 300)
    }

    pub fn with_timeout(base_url: &str, timeout_secs: u64) -> Self {
        Self::with_timeout_and_key(base_url, timeout_secs, "")
    }

    pub fn with_timeout_and_key(base_url: &str, timeout_secs: u64, api_key: &str) -> Self {
        // See OllamaBackend::with_timeout: no total `.timeout()` so streamed
        // chat/completions are not aborted mid-generation; a connect timeout
        // plus a per-read idle timeout bound the failure modes that matter,
        // and the quick metadata calls re-apply a total deadline per request.
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .read_timeout(Duration::from_secs(timeout_secs))
            .build()
            .expect("failed to build HTTP client");
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            timeout_secs,
        }
    }

    fn authed(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.api_key.is_empty() {
            req
        } else {
            req.bearer_auth(&self.api_key)
        }
    }
}

#[async_trait]
impl Backend for OpenAiBackend {
    fn kind(&self) -> &'static str {
        "openai"
    }

    async fn list_models(&self) -> Result<OllamaTagsResponse, BackendError> {
        let resp = self
            .authed(
                self.client
                    .get(format!("{}/v1/models", self.base_url))
                    .timeout(Duration::from_secs(self.timeout_secs)),
            )
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(BackendError::Api { status, body });
        }
        let oa: OpenAiModelsResponse = resp.json().await?;
        // Translate OpenAI /v1/models -> Ollama /api/tags so the rest
        // of the system reads it unchanged. OpenAI doesn't carry
        // parameter_size / quantization metadata, so those stay None.
        Ok(OllamaTagsResponse {
            models: oa
                .data
                .into_iter()
                .map(|m| OllamaModel {
                    name: m.id,
                    model: None,
                    modified_at: None,
                    size: None,
                    details: Some(OllamaModelDetails {
                        family: m.owned_by,
                        parameter_size: None,
                        quantization_level: None,
                    }),
                })
                .collect(),
        })
    }

    async fn chat(&self, req: &OllamaChatRequest) -> Result<BackendStream, BackendError> {
        let want_stream = req.stream;
        let oa_req = ollama_chat_to_openai(req);
        let model = req.model.clone();
        let resp = self
            .authed(
                self.client
                    .post(format!("{}/v1/chat/completions", self.base_url))
                    .json(&oa_req),
            )
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(BackendError::Api { status, body });
        }

        if want_stream {
            // OpenAI streams SSE: `data: {...}\n\n`. We collect lines and
            // re-emit them as Ollama NDJSON one OllamaChatResponse per
            // line, with `done: true` on the final chunk.
            let upstream = resp
                .bytes_stream()
                .map(|item| item.map_err(std::io::Error::other));
            Ok(Box::pin(openai_sse_to_ollama_chat(upstream, model)))
        } else {
            // Non-streaming: parse one OpenAI response, emit one Ollama
            // line.
            let oa_resp: OpenAiChatResponse = resp.json().await?;
            let ollama_resp = openai_chat_resp_to_ollama(oa_resp, &model);
            let line = serde_json::to_vec(&ollama_resp)?;
            let mut bytes = line;
            bytes.push(b'\n');
            Ok(Box::pin(tokio_stream::iter(vec![Ok(Bytes::from(bytes))])))
        }
    }

    async fn generate(&self, req: &OllamaGenerateRequest) -> Result<BackendStream, BackendError> {
        let want_stream = req.stream;
        let oa_req = ollama_generate_to_openai(req);
        let model = req.model.clone();
        let resp = self
            .authed(
                self.client
                    .post(format!("{}/v1/completions", self.base_url))
                    .json(&oa_req),
            )
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(BackendError::Api { status, body });
        }

        if want_stream {
            let upstream = resp
                .bytes_stream()
                .map(|item| item.map_err(std::io::Error::other));
            Ok(Box::pin(openai_sse_to_ollama_generate(upstream, model)))
        } else {
            let oa_resp: OpenAiCompletionResponse = resp.json().await?;
            let ollama_resp = openai_completion_resp_to_ollama(oa_resp, &model);
            let line = serde_json::to_vec(&ollama_resp)?;
            let mut bytes = line;
            bytes.push(b'\n');
            Ok(Box::pin(tokio_stream::iter(vec![Ok(Bytes::from(bytes))])))
        }
    }

    async fn embed(&self, req: &OllamaEmbedRequest) -> Result<OllamaEmbedResponse, BackendError> {
        // OpenAI embeddings takes `input` (string or array) and `model`.
        // Ollama's OllamaEmbedRequest already mirrors that shape because
        // its `input` field is `serde_json::Value`.
        let oa_req = serde_json::json!({
            "model": req.model,
            "input": req.input,
        });
        let resp = self
            .authed(
                self.client
                    .post(format!("{}/v1/embeddings", self.base_url))
                    .timeout(Duration::from_secs(self.timeout_secs))
                    .json(&oa_req),
            )
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(BackendError::Api { status, body });
        }
        let oa_resp: OpenAiEmbeddingsResponse = resp.json().await?;
        let embeddings = oa_resp.data.into_iter().map(|d| d.embedding).collect();
        Ok(OllamaEmbedResponse {
            model: oa_resp.model,
            embeddings,
            prompt_eval_count: oa_resp.usage.map(|u| u.prompt_tokens),
        })
    }
}

// ── OpenAI wire types we deserialize from servers ──

#[derive(Debug, Deserialize)]
struct OpenAiModelsResponse {
    data: Vec<OpenAiModel>,
}

#[derive(Debug, Deserialize)]
struct OpenAiModel {
    id: String,
    #[serde(default)]
    owned_by: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChatResponse {
    #[serde(default)]
    choices: Vec<OpenAiChatChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChatChoice {
    message: OpenAiChatMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChatMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiCompletionResponse {
    #[serde(default)]
    choices: Vec<OpenAiCompletionChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiCompletionChoice {
    text: String,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
}

#[derive(Debug, Deserialize)]
struct OpenAiEmbeddingsResponse {
    model: String,
    data: Vec<OpenAiEmbedding>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiEmbedding {
    embedding: Vec<f64>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChatChunk {
    #[serde(default)]
    choices: Vec<OpenAiChatChunkChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChatChunkChoice {
    #[serde(default)]
    delta: OpenAiChatDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiChatDelta {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiCompletionChunk {
    #[serde(default)]
    choices: Vec<OpenAiCompletionChunkChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiCompletionChunkChoice {
    #[serde(default)]
    text: String,
    #[serde(default)]
    finish_reason: Option<String>,
}

// ── Outgoing OpenAI request types ──

#[derive(Debug, Serialize)]
struct OpenAiChatRequest {
    model: String,
    messages: Vec<OpenAiChatMessageOut>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
struct OpenAiChatMessageOut {
    role: String,
    /// Either a plain string (text-only) or an array of OpenAI content
    /// parts (`{type:"text",...}` + `{type:"image_url",...}`) for
    /// multimodal/vision messages. Kept as `Value` so both shapes
    /// serialize correctly on the wire.
    content: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct OpenAiCompletionRequest {
    model: String,
    prompt: String,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<Vec<String>>,
}

// ── Translation helpers ──

fn ollama_chat_to_openai(req: &OllamaChatRequest) -> OpenAiChatRequest {
    OpenAiChatRequest {
        model: req.model.clone(),
        messages: req
            .messages
            .iter()
            .map(|m| OpenAiChatMessageOut {
                role: m.role.clone(),
                content: openai_message_content(m),
            })
            .collect(),
        stream: req.stream,
        temperature: req.options.as_ref().and_then(|o| o.temperature),
        top_p: req.options.as_ref().and_then(|o| o.top_p),
        max_tokens: req.options.as_ref().and_then(|o| o.num_predict),
        stop: req.options.as_ref().and_then(|o| o.stop.clone()),
    }
}

/// Build the OpenAI `content` field for one message. When the message
/// carries images, emit the multimodal array form (a text part plus one
/// `image_url` part per image) so vision requests reach OpenAI-compatible
/// backends; otherwise emit the plain string form.
///
/// Images arrive as raw base64 (the `data:<mime>;base64,` wrapper was
/// stripped during the OpenAI -> Ollama translation), so we rebuild a data
/// URI and recover the mime type by sniffing the base64 prefix.
fn openai_message_content(m: &OllamaChatMessage) -> serde_json::Value {
    match &m.images {
        Some(images) if !images.is_empty() => {
            let mut parts: Vec<serde_json::Value> = Vec::with_capacity(images.len() + 1);
            // Keep the text alongside the images. Skip an empty text part so
            // image-only messages don't carry a useless `{text:""}`.
            if !m.content.is_empty() {
                parts.push(serde_json::json!({ "type": "text", "text": m.content }));
            }
            for img in images {
                let mime = sniff_image_mime(img);
                parts.push(serde_json::json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{mime};base64,{img}") },
                }));
            }
            serde_json::Value::Array(parts)
        }
        _ => serde_json::Value::String(m.content.clone()),
    }
}

/// Best-effort image mime sniff from a base64 payload's leading characters.
/// The first few base64 chars encode the file's magic bytes, so we can
/// recognize the common formats without decoding. Defaults to `image/jpeg`,
/// which also covers JPEG's own `/9j/` prefix and any unrecognized input.
fn sniff_image_mime(b64: &str) -> &'static str {
    if b64.starts_with("iVBORw0KGgo") {
        "image/png"
    } else if b64.starts_with("R0lGOD") {
        "image/gif"
    } else if b64.starts_with("UklGR") {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

fn ollama_generate_to_openai(req: &OllamaGenerateRequest) -> OpenAiCompletionRequest {
    OpenAiCompletionRequest {
        model: req.model.clone(),
        prompt: req.prompt.clone(),
        stream: req.stream,
        temperature: req.options.as_ref().and_then(|o| o.temperature),
        top_p: req.options.as_ref().and_then(|o| o.top_p),
        max_tokens: req.options.as_ref().and_then(|o| o.num_predict),
        stop: req.options.as_ref().and_then(|o| o.stop.clone()),
    }
}

fn openai_chat_resp_to_ollama(resp: OpenAiChatResponse, model: &str) -> OllamaChatResponse {
    let first = resp.choices.into_iter().next();
    let (content, done_reason) = match first {
        Some(c) => (c.message.content.unwrap_or_default(), c.finish_reason),
        None => (String::new(), None),
    };
    OllamaChatResponse {
        model: model.to_string(),
        message: OllamaChatMessage {
            role: "assistant".to_string(),
            content,
            images: None,
            tool_calls: None,
        },
        done: true,
        done_reason,
        prompt_eval_count: resp.usage.as_ref().map(|u| u.prompt_tokens),
        eval_count: resp.usage.as_ref().map(|u| u.completion_tokens),
    }
}

fn openai_completion_resp_to_ollama(
    resp: OpenAiCompletionResponse,
    model: &str,
) -> OllamaGenerateResponse {
    let first = resp.choices.into_iter().next();
    let (response, done_reason) = match first {
        Some(c) => (c.text, c.finish_reason),
        None => (String::new(), None),
    };
    OllamaGenerateResponse {
        model: model.to_string(),
        response,
        done: true,
        done_reason,
        prompt_eval_count: resp.usage.as_ref().map(|u| u.prompt_tokens),
        eval_count: resp.usage.as_ref().map(|u| u.completion_tokens),
    }
}

/// Convert an OpenAI SSE `data: {...}\n\n` chat-completions stream into
/// Ollama NDJSON. Each non-`[DONE]` data event becomes one
/// OllamaChatResponse line. A synthetic `done: true` line is emitted on
/// `[DONE]` so the downstream parser sees a clean termination.
fn openai_sse_to_ollama_chat<S>(
    upstream: S,
    model: String,
) -> impl tokio_stream::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: tokio_stream::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    stream! {
        let mut buffer: Vec<u8> = Vec::new();
        let mut last_usage: Option<OpenAiUsage> = None;
        tokio::pin!(upstream);
        while let Some(chunk) = upstream.next().await {
            let chunk = match chunk {
                Ok(b) => b,
                Err(e) => { yield Err(e); return; }
            };
            buffer.extend_from_slice(&chunk);

            // Split on \n. SSE specifies \n\n between events but
            // servers vary; consuming line by line and skipping blanks
            // is robust.
            while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                let line = buffer.drain(..=pos).collect::<Vec<u8>>();
                let line = std::str::from_utf8(&line[..line.len() - 1])
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                if line.is_empty() || !line.starts_with("data:") {
                    continue;
                }
                let payload = line[5..].trim();
                if payload == "[DONE]" {
                    // Emit a synthetic Ollama "done" final line.
                    let final_resp = OllamaChatResponse {
                        model: model.clone(),
                        message: OllamaChatMessage {
                            role: "assistant".to_string(),
                            content: String::new(),
                            images: None,
                            tool_calls: None,
                        },
                        done: true,
                        done_reason: Some("stop".to_string()),
                        prompt_eval_count: last_usage.as_ref().map(|u| u.prompt_tokens),
                        eval_count: last_usage.as_ref().map(|u| u.completion_tokens),
                    };
                    let mut out = serde_json::to_vec(&final_resp).map_err(std::io::Error::other)?;
                    out.push(b'\n');
                    yield Ok(Bytes::from(out));
                    return;
                }
                let chunk: OpenAiChatChunk = match serde_json::from_str(payload) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                if chunk.usage.is_some() {
                    last_usage = chunk.usage;
                }
                let (content, finish_reason) = match chunk.choices.into_iter().next() {
                    Some(c) => (c.delta.content.unwrap_or_default(), c.finish_reason),
                    None => (String::new(), None),
                };
                let resp = OllamaChatResponse {
                    model: model.clone(),
                    message: OllamaChatMessage {
                        role: "assistant".to_string(),
                        content,
                        images: None,
                        tool_calls: None,
                    },
                    done: finish_reason.is_some(),
                    done_reason: finish_reason,
                    prompt_eval_count: None,
                    eval_count: None,
                };
                let mut out = serde_json::to_vec(&resp).map_err(std::io::Error::other)?;
                out.push(b'\n');
                yield Ok(Bytes::from(out));
            }
        }
    }
}

fn openai_sse_to_ollama_generate<S>(
    upstream: S,
    model: String,
) -> impl tokio_stream::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: tokio_stream::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    stream! {
        let mut buffer: Vec<u8> = Vec::new();
        let mut last_usage: Option<OpenAiUsage> = None;
        tokio::pin!(upstream);
        while let Some(chunk) = upstream.next().await {
            let chunk = match chunk {
                Ok(b) => b,
                Err(e) => { yield Err(e); return; }
            };
            buffer.extend_from_slice(&chunk);
            while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                let line = buffer.drain(..=pos).collect::<Vec<u8>>();
                let line = std::str::from_utf8(&line[..line.len() - 1])
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                if line.is_empty() || !line.starts_with("data:") {
                    continue;
                }
                let payload = line[5..].trim();
                if payload == "[DONE]" {
                    let final_resp = OllamaGenerateResponse {
                        model: model.clone(),
                        response: String::new(),
                        done: true,
                        done_reason: Some("stop".to_string()),
                        prompt_eval_count: last_usage.as_ref().map(|u| u.prompt_tokens),
                        eval_count: last_usage.as_ref().map(|u| u.completion_tokens),
                    };
                    let mut out = serde_json::to_vec(&final_resp).map_err(std::io::Error::other)?;
                    out.push(b'\n');
                    yield Ok(Bytes::from(out));
                    return;
                }
                let chunk: OpenAiCompletionChunk = match serde_json::from_str(payload) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                if chunk.usage.is_some() {
                    last_usage = chunk.usage;
                }
                let (text, finish_reason) = match chunk.choices.into_iter().next() {
                    Some(c) => (c.text, c.finish_reason),
                    None => (String::new(), None),
                };
                let resp = OllamaGenerateResponse {
                    model: model.clone(),
                    response: text,
                    done: finish_reason.is_some(),
                    done_reason: finish_reason,
                    prompt_eval_count: None,
                    eval_count: None,
                };
                let mut out = serde_json::to_vec(&resp).map_err(std::io::Error::other)?;
                out.push(b'\n');
                yield Ok(Bytes::from(out));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ollama_types::OllamaOptions;

    #[test]
    fn chat_translation_passes_options_through() {
        let req = OllamaChatRequest {
            model: "m".into(),
            messages: vec![OllamaChatMessage {
                role: "user".into(),
                content: "hi".into(),
                images: None,
                tool_calls: None,
            }],
            stream: true,
            options: Some(OllamaOptions {
                temperature: Some(0.7),
                top_p: Some(0.9),
                num_predict: Some(128),
                stop: Some(vec!["</s>".into()]),
                repeat_penalty: None,
            }),
            tools: None,
        };
        let oa = ollama_chat_to_openai(&req);
        assert_eq!(oa.model, "m");
        assert!(oa.stream);
        assert_eq!(oa.temperature, Some(0.7));
        assert_eq!(oa.top_p, Some(0.9));
        assert_eq!(oa.max_tokens, Some(128));
        assert_eq!(oa.stop.as_deref(), Some(&["</s>".to_string()][..]));
    }

    #[test]
    fn openai_chat_response_translation() {
        let oa = OpenAiChatResponse {
            choices: vec![OpenAiChatChoice {
                message: OpenAiChatMessage {
                    content: Some("hello".into()),
                },
                finish_reason: Some("stop".into()),
            }],
            usage: Some(OpenAiUsage {
                prompt_tokens: 5,
                completion_tokens: 1,
            }),
        };
        let ollama = openai_chat_resp_to_ollama(oa, "m");
        assert_eq!(ollama.message.content, "hello");
        assert_eq!(ollama.done_reason.as_deref(), Some("stop"));
        assert_eq!(ollama.prompt_eval_count, Some(5));
        assert_eq!(ollama.eval_count, Some(1));
    }

    fn user_message(content: &str, images: Option<Vec<String>>) -> OllamaChatRequest {
        OllamaChatRequest {
            model: "m".into(),
            messages: vec![OllamaChatMessage {
                role: "user".into(),
                content: content.into(),
                images,
                tool_calls: None,
            }],
            stream: false,
            options: None,
            tools: None,
        }
    }

    #[test]
    fn chat_translation_emits_multimodal_parts_when_images_present() {
        // base64 of a PNG header so the mime sniff picks image/png.
        let req = user_message("what is this?", Some(vec!["iVBORw0KGgoFAKE".into()]));
        let oa = ollama_chat_to_openai(&req);
        let arr = oa.messages[0]
            .content
            .as_array()
            .expect("content must be a multimodal parts array");
        assert_eq!(arr.len(), 2, "one text part + one image part");
        assert_eq!(arr[0]["type"], "text");
        assert_eq!(arr[0]["text"], "what is this?");
        assert_eq!(arr[1]["type"], "image_url");
        assert_eq!(
            arr[1]["image_url"]["url"]
                .as_str()
                .expect("image url must be a string"),
            "data:image/png;base64,iVBORw0KGgoFAKE",
        );
    }

    #[test]
    fn chat_translation_keeps_plain_string_when_no_images() {
        let req = user_message("hi", None);
        let oa = ollama_chat_to_openai(&req);
        assert_eq!(
            oa.messages[0].content,
            serde_json::Value::String("hi".into()),
        );
    }

    #[test]
    fn chat_translation_emits_image_only_array_when_text_empty() {
        let req = user_message("", Some(vec!["/9j/4AAQ".into()]));
        let oa = ollama_chat_to_openai(&req);
        let arr = oa.messages[0].content.as_array().unwrap();
        assert_eq!(arr.len(), 1, "no empty text part for an image-only message");
        assert_eq!(arr[0]["type"], "image_url");
        assert_eq!(
            arr[0]["image_url"]["url"].as_str().unwrap(),
            "data:image/jpeg;base64,/9j/4AAQ",
        );
    }

    #[test]
    fn sniff_image_mime_detects_common_formats() {
        assert_eq!(sniff_image_mime("iVBORw0KGgoAAA"), "image/png");
        assert_eq!(sniff_image_mime("R0lGODlhAQ"), "image/gif");
        assert_eq!(sniff_image_mime("UklGRiQAAA"), "image/webp");
        assert_eq!(sniff_image_mime("/9j/4AAQSkZ"), "image/jpeg");
        // Unknown payloads default to jpeg rather than dropping the image.
        assert_eq!(sniff_image_mime("zzzzunknown"), "image/jpeg");
    }

    #[test]
    fn openai_completion_response_translation() {
        let oa = OpenAiCompletionResponse {
            choices: vec![OpenAiCompletionChoice {
                text: "world".into(),
                finish_reason: Some("length".into()),
            }],
            usage: Some(OpenAiUsage {
                prompt_tokens: 3,
                completion_tokens: 1,
            }),
        };
        let ollama = openai_completion_resp_to_ollama(oa, "m");
        assert_eq!(ollama.response, "world");
        assert_eq!(ollama.done_reason.as_deref(), Some("length"));
    }
}

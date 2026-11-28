//! OpenAI-compatible HTTP backend.
//!
//! Talks /v1/chat/completions, /v1/completions, /v1/embeddings, and
//! /v1/models on any server that follows the OpenAI REST shape: vLLM,
//! llama.cpp's `llama-server`, mlx-lm.server, LiteLLM, LM Studio, and
//! (with a feature flag) Ollama itself.
//!
//! Internally the rest of InferMesh still speaks Ollama-flavored types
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
    /// Fails only if the HTTP client cannot be built. See
    /// [`crate::backend::build_http_client`].
    pub fn new(base_url: &str) -> Result<Self, BackendError> {
        Self::with_timeout(base_url, 300)
    }

    pub fn with_timeout(base_url: &str, timeout_secs: u64) -> Result<Self, BackendError> {
        Self::with_timeout_and_key(base_url, timeout_secs, "")
    }

    pub fn with_timeout_and_key(
        base_url: &str,
        timeout_secs: u64,
        api_key: &str,
    ) -> Result<Self, BackendError> {
        // See OllamaBackend::with_timeout: no total `.timeout()` so streamed
        // chat/completions are not aborted mid-generation; a connect timeout
        // plus a per-read idle timeout bound the failure modes that matter,
        // and the quick metadata calls re-apply a total deadline per request.
        let client = crate::backend::build_http_client(
            Client::builder()
                .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
                .read_timeout(Duration::from_secs(timeout_secs)),
        )?;
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            timeout_secs,
        })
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
    #[serde(default)]
    tool_calls: Option<Vec<OpenAiToolCall>>,
}

/// Tool call as an OpenAI-compatible backend returns it (non-streaming).
/// `arguments` is a JSON *string* per the OpenAI spec.
#[derive(Debug, Deserialize)]
struct OpenAiToolCall {
    #[serde(default)]
    function: Option<OpenAiToolCallFunction>,
}

#[derive(Debug, Deserialize)]
struct OpenAiToolCallFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// Tool-call fragment in a streaming delta. OpenAI streams a call's name in
/// the first fragment and its `arguments` string across many fragments,
/// correlated by `index`.
#[derive(Debug, Deserialize)]
struct OpenAiToolCallChunk {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    function: Option<OpenAiToolCallFunction>,
}

/// Convert finished `(name, arguments-string)` tool calls into the
/// Ollama-shaped `[{function:{name, arguments}}]` JSON the rest of the
/// system expects, where `arguments` is a JSON *object* (re-parsed from the
/// OpenAI string so `translate::ollama_tool_calls_to_openai` re-stringifies
/// it cleanly). Calls with no name are dropped; empty arguments become `{}`.
fn ollama_tool_calls_from_parts(parts: &[(String, String)]) -> Option<Vec<serde_json::Value>> {
    let calls: Vec<serde_json::Value> = parts
        .iter()
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, args)| {
            let arguments = if args.trim().is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str::<serde_json::Value>(args)
                    .unwrap_or_else(|_| serde_json::Value::String(args.clone()))
            };
            serde_json::json!({ "function": { "name": name, "arguments": arguments } })
        })
        .collect();
    if calls.is_empty() { None } else { Some(calls) }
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
    #[serde(default)]
    tool_calls: Option<Vec<OpenAiToolCallChunk>>,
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
    /// Tool definitions, forwarded verbatim. Ollama and OpenAI share the
    /// `[{type:"function", function:{...}}]` shape, and `translate.rs`
    /// already carries the originating request's tools through as raw JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<serde_json::Value>,
    /// Tool-choice directive, forwarded verbatim ("none" / "auto" /
    /// "required" / a specific function object).
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
    /// `stream_options` (e.g. `{"include_usage": true}`), forwarded so the
    /// upstream server emits a final usage chunk for streaming requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct OpenAiChatMessageOut {
    role: String,
    /// Either a plain string (text-only) or an array of OpenAI content
    /// parts (`{type:"text",...}` + `{type:"image_url",...}`) for
    /// multimodal/vision messages. Kept as `Value` so both shapes
    /// serialize correctly on the wire.
    content: serde_json::Value,
    /// A prior assistant turn's tool calls, in OpenAI shape
    /// (`[{id, type, function:{name, arguments}}]`) with the client's
    /// original ids, so the backend can match tool results to their calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<serde_json::Value>,
    /// On a tool result message, the id of the assistant call it answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// Optional participant / tool-function name.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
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
    /// `stream_options` forwarded so the upstream server emits a final usage
    /// chunk for streaming requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<serde_json::Value>,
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
                // Re-emit assistant tool_calls in OpenAI shape with the
                // client's original ids so tool results can be matched.
                tool_calls: crate::translate::ollama_tool_calls_to_openai(m.tool_calls.as_ref())
                    .and_then(|calls| serde_json::to_value(calls).ok()),
                tool_call_id: m.tool_call_id.clone(),
                name: m.tool_name.clone(),
            })
            .collect(),
        stream: req.stream,
        temperature: req.options.as_ref().and_then(|o| o.temperature),
        top_p: req.options.as_ref().and_then(|o| o.top_p),
        max_tokens: req.options.as_ref().and_then(|o| o.num_predict),
        stop: req.options.as_ref().and_then(|o| o.stop.clone()),
        tools: req.tools.clone(),
        tool_choice: req.tool_choice.clone(),
        stream_options: req.stream_options.clone(),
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
        stream_options: req.stream_options.clone(),
    }
}

fn openai_chat_resp_to_ollama(resp: OpenAiChatResponse, model: &str) -> OllamaChatResponse {
    let first = resp.choices.into_iter().next();
    let (content, done_reason, tool_calls) = match first {
        Some(c) => {
            let parts: Vec<(String, String)> = c
                .message
                .tool_calls
                .unwrap_or_default()
                .into_iter()
                .map(|tc| {
                    let f = tc.function.unwrap_or(OpenAiToolCallFunction {
                        name: None,
                        arguments: None,
                    });
                    (f.name.unwrap_or_default(), f.arguments.unwrap_or_default())
                })
                .collect();
            (
                c.message.content.unwrap_or_default(),
                c.finish_reason,
                ollama_tool_calls_from_parts(&parts),
            )
        }
        None => (String::new(), None, None),
    };
    OllamaChatResponse {
        model: model.to_string(),
        message: OllamaChatMessage {
            role: "assistant".to_string(),
            content,
            images: None,
            tool_calls,
            tool_name: None,
            tool_call_id: None,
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
/// Ollama NDJSON.
///
/// Content deltas are emitted as non-terminal (`done: false`) lines as they
/// arrive, including any content that shares a chunk with a `finish_reason`
/// (so the trailing token is never dropped). Streamed tool-call fragments
/// are accumulated by index across chunks and emitted, fully assembled, on a
/// single terminal (`done: true`) line. Exactly one terminal line is
/// produced: on the first `finish_reason`, or on `[DONE]`, or at stream end,
/// so downstream never sees a duplicate or missing termination.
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
        // Accumulated (name, arguments) per tool-call index.
        let mut tool_parts: Vec<(String, String)> = Vec::new();
        // Captured from the finish_reason chunk; the terminal line is deferred
        // until [DONE]/stream end so a trailing usage-only chunk (which OpenAI
        // sends after finish_reason when stream_options.include_usage is set)
        // is still folded into the token counts.
        let mut done_reason: Option<String> = None;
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
                    let mut out = serde_json::to_vec(&chat_terminal_line(
                        &model,
                        ollama_tool_calls_from_parts(&tool_parts),
                        done_reason.as_deref().unwrap_or("stop"),
                        last_usage.as_ref(),
                    ))
                    .map_err(std::io::Error::other)?;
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
                let (content, finish_reason, tool_calls) = match chunk.choices.into_iter().next() {
                    Some(c) => (
                        c.delta.content.unwrap_or_default(),
                        c.finish_reason,
                        c.delta.tool_calls,
                    ),
                    None => (String::new(), None, None),
                };

                // Merge any streamed tool-call fragments into the accumulator.
                if let Some(frags) = tool_calls {
                    for frag in frags {
                        let idx = frag.index.unwrap_or(0);
                        if tool_parts.len() <= idx {
                            tool_parts.resize(idx + 1, (String::new(), String::new()));
                        }
                        if let Some(f) = frag.function {
                            if let Some(name) = f.name.filter(|n| !n.is_empty()) {
                                tool_parts[idx].0 = name;
                            }
                            if let Some(args) = f.arguments {
                                tool_parts[idx].1.push_str(&args);
                            }
                        }
                    }
                }

                // Emit content (if any) as a non-terminal line, even when this
                // chunk also carries the finish_reason.
                if !content.is_empty() {
                    let resp = OllamaChatResponse {
                        model: model.clone(),
                        message: OllamaChatMessage {
                            role: "assistant".to_string(),
                            content,
                            images: None,
                            tool_calls: None,
                            tool_name: None,
                            tool_call_id: None,
                        },
                        done: false,
                        done_reason: None,
                        prompt_eval_count: None,
                        eval_count: None,
                    };
                    let mut out = serde_json::to_vec(&resp).map_err(std::io::Error::other)?;
                    out.push(b'\n');
                    yield Ok(Bytes::from(out));
                }

                // Remember the finish reason but defer the terminal line so a
                // later usage-only chunk can still contribute token counts.
                if let Some(reason) = finish_reason {
                    done_reason = Some(reason);
                }
            }
        }

        // Stream closed without a [DONE] sentinel: still emit one terminal
        // line so downstream sees a clean termination.
        let mut out = serde_json::to_vec(&chat_terminal_line(
            &model,
            ollama_tool_calls_from_parts(&tool_parts),
            done_reason.as_deref().unwrap_or("stop"),
            last_usage.as_ref(),
        ))
        .map_err(std::io::Error::other)?;
        out.push(b'\n');
        yield Ok(Bytes::from(out));
    }
}

/// Build the single terminal Ollama chat line for a streamed response.
fn chat_terminal_line(
    model: &str,
    tool_calls: Option<Vec<serde_json::Value>>,
    done_reason: &str,
    usage: Option<&OpenAiUsage>,
) -> OllamaChatResponse {
    OllamaChatResponse {
        model: model.to_string(),
        message: OllamaChatMessage {
            role: "assistant".to_string(),
            content: String::new(),
            images: None,
            tool_calls,
            tool_name: None,
            tool_call_id: None,
        },
        done: true,
        done_reason: Some(done_reason.to_string()),
        prompt_eval_count: usage.map(|u| u.prompt_tokens),
        eval_count: usage.map(|u| u.completion_tokens),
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
        let mut done_reason: Option<String> = None;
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
                    let mut out = serde_json::to_vec(&generate_terminal_line(
                        &model,
                        done_reason.as_deref().unwrap_or("stop"),
                        last_usage.as_ref(),
                    ))
                    .map_err(std::io::Error::other)?;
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

                // Emit text (if any) as a non-terminal line, even when this
                // chunk also carries the finish_reason.
                if !text.is_empty() {
                    let resp = OllamaGenerateResponse {
                        model: model.clone(),
                        response: text,
                        done: false,
                        done_reason: None,
                        prompt_eval_count: None,
                        eval_count: None,
                    };
                    let mut out = serde_json::to_vec(&resp).map_err(std::io::Error::other)?;
                    out.push(b'\n');
                    yield Ok(Bytes::from(out));
                }

                // Defer the terminal line so a later usage-only chunk still
                // contributes token counts.
                if let Some(reason) = finish_reason {
                    done_reason = Some(reason);
                }
            }
        }

        let mut out = serde_json::to_vec(&generate_terminal_line(
            &model,
            done_reason.as_deref().unwrap_or("stop"),
            last_usage.as_ref(),
        ))
        .map_err(std::io::Error::other)?;
        out.push(b'\n');
        yield Ok(Bytes::from(out));
    }
}

/// Build the single terminal Ollama generate line for a streamed response.
fn generate_terminal_line(
    model: &str,
    done_reason: &str,
    usage: Option<&OpenAiUsage>,
) -> OllamaGenerateResponse {
    OllamaGenerateResponse {
        model: model.to_string(),
        response: String::new(),
        done: true,
        done_reason: Some(done_reason.to_string()),
        prompt_eval_count: usage.map(|u| u.prompt_tokens),
        eval_count: usage.map(|u| u.completion_tokens),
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
                tool_name: None,
                tool_call_id: None,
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
            tool_choice: None,
            stream_options: None,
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
    fn tool_call_id_survives_openai_to_internal_to_openai_round_trip() {
        use crate::openai_types::{
            ChatCompletionRequest, ChatMessage, MessageContent, ToolCall, ToolCallFunction,
        };
        // [user, assistant(tool_calls id=call_abc), tool(result tool_call_id=call_abc)]
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![
                ChatMessage {
                    role: "user".to_string(),
                    content: Some(MessageContent::Text("weather in Paris?".to_string())),
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                },
                ChatMessage {
                    role: "assistant".to_string(),
                    content: None,
                    tool_calls: Some(vec![ToolCall {
                        id: "call_abc".to_string(),
                        call_type: "function".to_string(),
                        function: ToolCallFunction {
                            name: "get_weather".to_string(),
                            arguments: "{\"location\":\"Paris\"}".to_string(),
                        },
                    }]),
                    tool_call_id: None,
                    name: None,
                },
                ChatMessage {
                    role: "tool".to_string(),
                    content: Some(MessageContent::Text("18C".to_string())),
                    tool_calls: None,
                    tool_call_id: Some("call_abc".to_string()),
                    name: Some("get_weather".to_string()),
                },
            ],
            temperature: None,
            top_p: None,
            n: None,
            stream: None,
            stop: None,
            max_tokens: None,
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
            stream_options: None,
        };

        // OpenAI -> internal (Ollama shape) -> OpenAI request body.
        let ollama = crate::translate::chat_request_to_ollama(&req, false);
        let out = ollama_chat_to_openai(&ollama);

        // Assistant tool_calls are forwarded with the client's original id and
        // stringified arguments, so a strict backend can match results to them.
        let assistant = &out.messages[1];
        let calls = assistant
            .tool_calls
            .as_ref()
            .expect("assistant tool_calls forwarded");
        assert_eq!(calls[0]["id"], "call_abc");
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert_eq!(
            calls[0]["function"]["arguments"],
            "{\"location\":\"Paris\"}"
        );

        // The tool result keeps its linkage back to that call.
        let tool_msg = &out.messages[2];
        assert_eq!(tool_msg.role, "tool");
        assert_eq!(tool_msg.tool_call_id.as_deref(), Some("call_abc"));
        assert_eq!(tool_msg.name.as_deref(), Some("get_weather"));
    }

    #[test]
    fn openai_chat_response_translation() {
        let oa = OpenAiChatResponse {
            choices: vec![OpenAiChatChoice {
                message: OpenAiChatMessage {
                    content: Some("hello".into()),
                    tool_calls: None,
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
                tool_name: None,
                tool_call_id: None,
            }],
            stream: false,
            options: None,
            tools: None,
            tool_choice: None,
            stream_options: None,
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
    fn chat_translation_forwards_tools() {
        let mut req = user_message("hi", None);
        let tools = serde_json::json!([
            {"type": "function", "function": {"name": "get_weather"}}
        ]);
        req.tools = Some(tools.clone());
        let oa = ollama_chat_to_openai(&req);
        assert_eq!(oa.tools, Some(tools));
    }

    #[test]
    fn chat_translation_forwards_tool_choice() {
        let mut req = user_message("hi", None);
        req.tool_choice = Some(serde_json::json!("required"));
        let oa = ollama_chat_to_openai(&req);
        assert_eq!(oa.tool_choice, Some(serde_json::json!("required")));
    }

    #[test]
    fn chat_translation_forwards_stream_options() {
        let mut req = user_message("hi", None);
        req.stream_options = Some(serde_json::json!({ "include_usage": true }));
        let oa = ollama_chat_to_openai(&req);
        assert_eq!(
            oa.stream_options,
            Some(serde_json::json!({ "include_usage": true }))
        );
    }

    #[test]
    fn non_streaming_response_surfaces_tool_calls_in_ollama_shape() {
        let resp = OpenAiChatResponse {
            choices: vec![OpenAiChatChoice {
                message: OpenAiChatMessage {
                    content: None,
                    tool_calls: Some(vec![OpenAiToolCall {
                        function: Some(OpenAiToolCallFunction {
                            name: Some("get_weather".into()),
                            // OpenAI sends arguments as a JSON *string*.
                            arguments: Some("{\"location\":\"Paris\"}".into()),
                        }),
                    }]),
                },
                finish_reason: Some("tool_calls".into()),
            }],
            usage: None,
        };
        let ollama = openai_chat_resp_to_ollama(resp, "m");
        let calls = ollama
            .message
            .tool_calls
            .expect("tool calls must survive the round-trip");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        // arguments must be re-parsed into an object so the downstream
        // translate step re-stringifies it cleanly (not double-encoded).
        assert_eq!(calls[0]["function"]["arguments"]["location"], "Paris");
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

    async fn drive_chat_sse(input: &str) -> Vec<OllamaChatResponse> {
        let upstream = tokio_stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(
            input.to_string(),
        ))]);
        let out = openai_sse_to_ollama_chat(upstream, "m".to_string());
        tokio::pin!(out);
        let mut bytes = Vec::new();
        while let Some(item) = out.next().await {
            bytes.extend_from_slice(&item.unwrap());
        }
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<OllamaChatResponse>(l).unwrap())
            .collect()
    }

    async fn drive_generate_sse(input: &str) -> Vec<OllamaGenerateResponse> {
        let upstream = tokio_stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(
            input.to_string(),
        ))]);
        let out = openai_sse_to_ollama_generate(upstream, "m".to_string());
        tokio::pin!(out);
        let mut bytes = Vec::new();
        while let Some(item) = out.next().await {
            bytes.extend_from_slice(&item.unwrap());
        }
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<OllamaGenerateResponse>(l).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn streaming_chat_assembles_fragmented_tool_calls_on_terminal_line() {
        let input = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"location\\\":\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Paris\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let lines = drive_chat_sse(input).await;
        let done: Vec<_> = lines.iter().filter(|l| l.done).collect();
        assert_eq!(done.len(), 1, "exactly one terminal line");
        let calls = done[0]
            .message
            .tool_calls
            .as_ref()
            .expect("assembled tool calls on terminal");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert_eq!(calls[0]["function"]["arguments"]["location"], "Paris");
    }

    #[tokio::test]
    async fn streaming_chat_keeps_content_that_shares_a_chunk_with_finish_reason() {
        let input = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" world\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let lines = drive_chat_sse(input).await;
        let content: String = lines.iter().map(|l| l.message.content.as_str()).collect();
        assert_eq!(
            content, "Hello world",
            "the final token must not be dropped"
        );
        let done: Vec<_> = lines.iter().filter(|l| l.done).collect();
        assert_eq!(done.len(), 1, "no duplicate terminal line");
        assert_eq!(done[0].done_reason.as_deref(), Some("stop"));
    }

    #[tokio::test]
    async fn streaming_chat_terminates_once_via_done_when_no_finish_reason() {
        let input = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let lines = drive_chat_sse(input).await;
        assert_eq!(lines.iter().filter(|l| l.done).count(), 1);
        let content: String = lines.iter().map(|l| l.message.content.as_str()).collect();
        assert_eq!(content, "hi");
    }

    #[tokio::test]
    async fn streaming_chat_folds_in_trailing_usage_chunk() {
        // OpenAI sends usage in a separate chunk *after* the finish_reason
        // chunk (when stream_options.include_usage is set), before [DONE].
        // The terminal line must reflect those token counts, not zero.
        let input = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n",
            "data: [DONE]\n\n",
        );
        let lines = drive_chat_sse(input).await;
        let done: Vec<_> = lines.iter().filter(|l| l.done).collect();
        assert_eq!(done.len(), 1, "exactly one terminal line");
        assert_eq!(done[0].prompt_eval_count, Some(7));
        assert_eq!(done[0].eval_count, Some(3));
        assert_eq!(done[0].done_reason.as_deref(), Some("stop"));
    }

    #[tokio::test]
    async fn streaming_generate_folds_in_trailing_usage_chunk() {
        let input = concat!(
            "data: {\"choices\":[{\"text\":\"hi\",\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"text\":\"\",\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n",
        );
        let lines = drive_generate_sse(input).await;
        let done: Vec<_> = lines.iter().filter(|l| l.done).collect();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].prompt_eval_count, Some(11));
        assert_eq!(done[0].eval_count, Some(4));
    }

    #[tokio::test]
    async fn streaming_generate_keeps_content_that_shares_a_chunk_with_finish_reason() {
        let input = concat!(
            "data: {\"choices\":[{\"text\":\"foo\",\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"text\":\"bar\",\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let lines = drive_generate_sse(input).await;
        let text: String = lines.iter().map(|l| l.response.as_str()).collect();
        assert_eq!(text, "foobar");
        let done: Vec<_> = lines.iter().filter(|l| l.done).collect();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].done_reason.as_deref(), Some("length"));
    }
}

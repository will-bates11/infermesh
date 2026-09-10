use serde::{Deserialize, Serialize};

// ── Chat ──

#[derive(Debug, Serialize, Deserialize)]
pub struct OllamaChatRequest {
    pub model: String,
    pub messages: Vec<OllamaChatMessage>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<OllamaOptions>,
    /// Tool definitions forwarded from OpenAI-format requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<serde_json::Value>,
    /// Tool-choice directive forwarded from OpenAI-format requests
    /// ("none" / "auto" / "required" / a specific function object). Carried
    /// here so the OpenAI-compatible backend can forward it; Ollama's native
    /// API has no equivalent and ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    /// OpenAI `stream_options` (e.g. `{"include_usage": true}`), carried as
    /// raw JSON so the OpenAI-compatible backend can ask the upstream server
    /// to emit a final usage chunk. Ollama reports token counts natively and
    /// ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct OllamaChatMessage {
    pub role: String,
    pub content: String,
    /// Base64-encoded image data for multimodal requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<String>>,
    /// Tool calls returned by Ollama. The shape is
    /// `[{ "function": { "name": "...", "arguments": {...} } }, ...]`.
    /// Kept as untyped JSON so changes in Ollama's schema do not break parsing.
    /// On a replayed assistant message we additionally carry the originating
    /// OpenAI `id`/`type` per entry (Ollama ignores the extra keys) so the
    /// OpenAI-compatible backend can forward stable ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<serde_json::Value>>,
    /// Ollama's field for the function name a tool result answers. Populated
    /// from the OpenAI message `name` so tool results link correctly on the
    /// native Ollama backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// The OpenAI `tool_call_id` a tool result answers. Ollama itself keys
    /// tool results by `tool_name`, but we carry the id through unchanged so
    /// the OpenAI-compatible backend can reconstruct the call/result linkage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OllamaChatResponse {
    pub model: String,
    pub message: OllamaChatMessage,
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_eval_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_count: Option<u32>,
}

// ── Generate ──

#[derive(Debug, Serialize, Deserialize)]
pub struct OllamaGenerateRequest {
    pub model: String,
    pub prompt: String,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<OllamaOptions>,
    /// OpenAI `stream_options`, carried as raw JSON for the OpenAI-compatible
    /// backend. Ignored by the native Ollama backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OllamaGenerateResponse {
    pub model: String,
    pub response: String,
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_eval_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_count: Option<u32>,
}

// ── Pull (model download / warm) ──

#[derive(Debug, Serialize, Deserialize)]
pub struct OllamaPullRequest {
    pub model: String,
    pub stream: bool,
}

// ── Embeddings ──

#[derive(Debug, Serialize, Deserialize)]
pub struct OllamaEmbedRequest {
    pub model: String,
    /// Either a single string or a list of strings to embed.
    pub input: serde_json::Value,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct OllamaEmbedResponse {
    pub model: String,
    pub embeddings: Vec<Vec<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_eval_count: Option<u32>,
}

// ── Show (model metadata) ──

/// Subset of Ollama's `/api/show` response. `model_info` is a free-form map
/// whose keys are architecture-prefixed (e.g. `"llama.context_length"`,
/// `"qwen2.context_length"`), so context length is found by key suffix rather
/// than a fixed field name.
#[derive(Debug, Deserialize)]
pub struct OllamaShowResponse {
    #[serde(default)]
    pub model_info: std::collections::HashMap<String, serde_json::Value>,
}

impl OllamaShowResponse {
    /// Extract the model's context length from `model_info`, matching the
    /// `<arch>.context_length` key. Returns `None` when absent or not a
    /// u32-representable integer.
    pub fn context_length(&self) -> Option<u32> {
        self.model_info
            .iter()
            .find(|(k, _)| k.ends_with(".context_length"))
            .and_then(|(_, v)| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
    }
}

// ── Options ──

#[derive(Debug, Serialize, Deserialize)]
pub struct OllamaOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_predict: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    /// Translated from OpenAI presence_penalty / frequency_penalty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeat_penalty: Option<f64>,
}

// ── Tags (model list) ──

#[derive(Debug, Deserialize)]
pub struct OllamaTagsResponse {
    pub models: Vec<OllamaModel>,
}

#[derive(Debug, Deserialize)]
pub struct OllamaModel {
    pub name: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub modified_at: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub details: Option<OllamaModelDetails>,
}

#[derive(Debug, Deserialize)]
pub struct OllamaModelDetails {
    pub family: Option<String>,
    pub parameter_size: Option<String>,
    pub quantization_level: Option<String>,
}

// ── Ps (running models) ──

/// Ollama's `/api/ps`: the models currently loaded in memory, as opposed to
/// `/api/tags`, which lists everything pulled to disk whether resident or not.
#[derive(Debug, Deserialize)]
pub struct OllamaPsResponse {
    #[serde(default)]
    pub models: Vec<OllamaRunningModel>,
}

/// One resident model. `size` is what it occupies in total and `size_vram` how
/// much of that sits on the accelerator, so the pair distinguishes a model
/// fully on the GPU (equal) from one on the CPU (`size_vram` 0) from one
/// partially offloaded (between). Both are optional because a backend build
/// without GPU support omits them.
#[derive(Debug, Deserialize)]
pub struct OllamaRunningModel {
    pub name: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub size_vram: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_response_extracts_arch_prefixed_context_length() {
        let json = r#"{
            "model_info": {
                "general.architecture": "llama",
                "llama.context_length": 8192,
                "llama.embedding_length": 4096
            }
        }"#;
        let show: OllamaShowResponse = serde_json::from_str(json).unwrap();
        assert_eq!(show.context_length(), Some(8192));
    }

    #[test]
    fn show_response_context_length_none_when_absent() {
        let json = r#"{"model_info": {"general.architecture": "bert"}}"#;
        let show: OllamaShowResponse = serde_json::from_str(json).unwrap();
        assert_eq!(show.context_length(), None);

        // Empty / missing model_info also yields None.
        let empty: OllamaShowResponse = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.context_length(), None);
    }
}

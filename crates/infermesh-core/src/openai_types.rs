use serde::{Deserialize, Serialize};

// ── Message content (string or array-of-parts) ──

/// The `content` field of a chat message: either a plain string or an array
/// of content parts (text + image_url) for multimodal messages.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl MessageContent {
    /// Extract the combined text from any content variant.
    pub fn to_text(&self) -> String {
        match self {
            MessageContent::Text(s) => s.clone(),
            MessageContent::Parts(parts) => parts
                .iter()
                .filter_map(|p| p.text.as_deref())
                .collect::<Vec<_>>()
                .join(""),
        }
    }

    /// The first image part whose `url` is not an inline `data:` base64 URI
    /// (e.g. a hosted `http(s)` image). Local backends take base64, so the
    /// proxy rejects such requests rather than silently dropping the image.
    pub fn first_non_data_image_url(&self) -> Option<&str> {
        match self {
            MessageContent::Text(_) => None,
            MessageContent::Parts(parts) => parts.iter().find_map(|p| {
                p.image_url
                    .as_ref()
                    .map(|u| u.url.as_str())
                    .filter(|url| !url.starts_with("data:"))
            }),
        }
    }

    /// Extract base64 image data from data URIs (data:image/...;base64,<data>).
    pub fn extract_images(&self) -> Vec<String> {
        match self {
            MessageContent::Text(_) => vec![],
            MessageContent::Parts(parts) => parts
                .iter()
                .filter_map(|p| {
                    p.image_url.as_ref().and_then(|u| {
                        u.url
                            .strip_prefix("data:")
                            .and_then(|rest| rest.split_once(";base64,"))
                            .map(|(_, data)| data.to_string())
                    })
                })
                .collect(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ContentPart {
    #[serde(rename = "type")]
    pub part_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_url: Option<ImageUrl>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ImageUrl {
    pub url: String,
}

// ── Tool definitions ──

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: FunctionDefinition,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FunctionDefinition {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<serde_json::Value>,
}

// ── Chat Completions ──

#[derive(Debug, Deserialize, Clone)]
pub struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub n: Option<u32>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub stop: Option<Stop>,
    /// Upper bound on generated tokens. `max_completion_tokens` is the name
    /// newer OpenAI clients send for the same limit; without the alias it was
    /// an unknown field, silently dropped, and the request ran unbounded.
    #[serde(default, alias = "max_completion_tokens")]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub presence_penalty: Option<f64>,
    #[serde(default)]
    pub frequency_penalty: Option<f64>,
    #[serde(default)]
    pub user: Option<String>,
    /// Tool definitions (function calling).
    #[serde(default)]
    pub tools: Option<Vec<ToolDefinition>>,
    /// Tool choice: "none", "auto", "required", or a specific function object.
    #[serde(default)]
    pub tool_choice: Option<serde_json::Value>,
    /// Per-stream options. `stream_options.include_usage = true` requests a
    /// final SSE chunk that reports prompt and completion token counts.
    #[serde(default)]
    pub stream_options: Option<StreamOptions>,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct StreamOptions {
    #[serde(default)]
    pub include_usage: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<MessageContent>,
    /// Tool calls the assistant produced. None if the message is a regular
    /// text reply or the model did not invoke any tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// On a `role: "tool"` result message, the id of the assistant tool call
    /// this message answers. Preserved through translation so a downstream
    /// OpenAI-compatible backend can re-link the result to its call; stricter
    /// servers reject a tool result whose id does not match a prior call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Optional participant / function name. On a tool result message this is
    /// the function name (Ollama links tool results by name rather than id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A single tool call in the OpenAI format. Ollama emits `function.arguments`
/// as a JSON object; OpenAI requires a stringified JSON. Translation happens
/// in `translate::ollama_tool_calls_to_openai`.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: ToolCallFunction,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolCallFunction {
    pub name: String,
    /// Stringified JSON of the arguments object.
    pub arguments: String,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum Stop {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Debug, Serialize)]
pub struct ChatCompletionResponse {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Vec<ChatChoice>,
    pub usage: Usage,
}

#[derive(Debug, Serialize)]
pub struct ChatChoice {
    pub index: u32,
    pub message: ChatMessage,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Serialize, Default)]
pub struct ChatCompletionChunk {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Vec<ChatChunkChoice>,
    /// Final usage chunk: only emitted when stream_options.include_usage is
    /// set. The OpenAI spec lets servers send a chunk with `choices: []` and
    /// `usage` populated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

#[derive(Debug, Serialize)]
pub struct ChatChunkChoice {
    pub index: u32,
    pub delta: ChatDelta,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Serialize, Default)]
pub struct ChatDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

// ── Completions (legacy) ──

/// The `/v1/completions` `prompt` field. The OpenAI legacy API accepts a
/// single string or an array of strings (a batch). Mirrors [`Stop`].
#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum Prompt {
    Single(String),
    Multiple(Vec<String>),
}

impl Prompt {
    /// The single prompt string when this represents one prompt: a bare string
    /// or a one-element array. Returns `None` for an empty or multi-element
    /// array, which is a batch request the proxy does not support.
    pub fn as_single(&self) -> Option<&str> {
        match self {
            Prompt::Single(s) => Some(s),
            Prompt::Multiple(v) if v.len() == 1 => Some(&v[0]),
            Prompt::Multiple(_) => None,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct CompletionRequest {
    pub model: String,
    pub prompt: Prompt,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub n: Option<u32>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub stop: Option<Stop>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub presence_penalty: Option<f64>,
    #[serde(default)]
    pub frequency_penalty: Option<f64>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub stream_options: Option<StreamOptions>,
}

#[derive(Debug, Serialize)]
pub struct CompletionResponse {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Vec<CompletionChoice>,
    pub usage: Usage,
}

#[derive(Debug, Serialize)]
pub struct CompletionChoice {
    pub index: u32,
    pub text: String,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Serialize, Default)]
pub struct CompletionChunk {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Vec<CompletionChunkChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

#[derive(Debug, Serialize)]
pub struct CompletionChunkChoice {
    pub index: u32,
    pub text: String,
    pub finish_reason: Option<String>,
}

// ── Embeddings ──

#[derive(Debug, Deserialize)]
pub struct EmbeddingRequest {
    pub model: String,
    /// A single string or an array of strings to embed.
    pub input: serde_json::Value,
    #[serde(default)]
    pub user: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct EmbeddingResponse {
    pub object: String,
    pub model: String,
    pub data: Vec<EmbeddingObject>,
    pub usage: EmbeddingUsage,
}

#[derive(Debug, Serialize)]
pub struct EmbeddingObject {
    pub object: String,
    pub index: usize,
    pub embedding: Vec<f64>,
}

#[derive(Debug, Serialize)]
pub struct EmbeddingUsage {
    pub prompt_tokens: u32,
    pub total_tokens: u32,
}

// ── Models ──

#[derive(Debug, Serialize)]
pub struct ModelsResponse {
    pub object: String,
    pub data: Vec<Model>,
}

#[derive(Debug, Serialize)]
pub struct Model {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub owned_by: String,
    /// InferMesh catalog extension: where this model can be served and what it
    /// can do. Absent (skipped) for a bare listing; OpenAI clients ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub infermesh: Option<ModelProvenance>,
}

/// The `infermesh` extension on a [`Model`]: which nodes can serve it and the
/// aggregated capability metadata across them. Lets a catalog-aware client
/// pick a model by capability (e.g. vision) or see the fleet's coverage,
/// while remaining invisible to a plain OpenAI client.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ModelProvenance {
    /// Where a request for this model can go: `"local"`, `"mesh:<node>"` for
    /// a peer that serves it, or `"via:<node>"` for a peer that does not
    /// serve it but can reach a node that does. An inference-scoped API key
    /// sees `"mesh"` in place of the last two, without the node name.
    pub providers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameter_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    /// Structured capabilities, e.g. `["vision"]`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Maximum context window (tokens), when a serving node reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u32>,
}

// ── Shared ──

#[derive(Debug, Serialize)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: ErrorBody,
}

#[derive(Debug, Serialize)]
pub struct ErrorBody {
    pub message: String,
    pub r#type: String,
    pub code: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_accepts_string_and_single_element_array() {
        let single: CompletionRequest =
            serde_json::from_str(r#"{"model":"m","prompt":"hello"}"#).unwrap();
        assert_eq!(single.prompt.as_single(), Some("hello"));

        let one: CompletionRequest =
            serde_json::from_str(r#"{"model":"m","prompt":["hello"]}"#).unwrap();
        assert_eq!(one.prompt.as_single(), Some("hello"));
    }

    #[test]
    fn prompt_batch_array_has_no_single() {
        let many: CompletionRequest =
            serde_json::from_str(r#"{"model":"m","prompt":["a","b"]}"#).unwrap();
        assert_eq!(many.prompt.as_single(), None);

        let empty: CompletionRequest =
            serde_json::from_str(r#"{"model":"m","prompt":[]}"#).unwrap();
        assert_eq!(empty.prompt.as_single(), None);
    }

    #[test]
    fn hosted_image_url_is_detected() {
        let content = MessageContent::Parts(vec![
            ContentPart {
                part_type: "text".to_string(),
                text: Some("describe this".to_string()),
                image_url: None,
            },
            ContentPart {
                part_type: "image_url".to_string(),
                text: None,
                image_url: Some(ImageUrl {
                    url: "https://example.com/cat.png".to_string(),
                }),
            },
        ]);
        assert_eq!(
            content.first_non_data_image_url(),
            Some("https://example.com/cat.png")
        );
    }

    #[test]
    fn data_uri_image_is_not_flagged_as_hosted() {
        let content = MessageContent::Parts(vec![ContentPart {
            part_type: "image_url".to_string(),
            text: None,
            image_url: Some(ImageUrl {
                url: "data:image/png;base64,AAAA".to_string(),
            }),
        }]);
        assert_eq!(content.first_non_data_image_url(), None);
        assert_eq!(content.extract_images(), vec!["AAAA".to_string()]);
    }

    #[test]
    fn plain_text_content_has_no_image_url() {
        let content = MessageContent::Text("just text".to_string());
        assert_eq!(content.first_non_data_image_url(), None);
    }
}

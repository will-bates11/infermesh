use crate::ollama_types::*;
use crate::openai_types::*;

// ── Model name normalization ──

/// Normalize a model name for comparison by stripping a trailing `:latest` tag.
/// `llama3.2` and `llama3.2:latest` compare equal after normalization.
pub fn normalize_model_name(name: &str) -> &str {
    name.strip_suffix(":latest").unwrap_or(name)
}

/// Return true if two model names refer to the same model, accounting for the
/// implicit `:latest` suffix that Ollama may or may not append.
pub fn models_match(a: &str, b: &str) -> bool {
    normalize_model_name(a) == normalize_model_name(b)
}

/// Map Ollama's `done_reason` to the OpenAI `finish_reason` string. Used by
/// both streaming and non-streaming response builders so the two paths agree.
pub fn map_finish_reason(done_reason: Option<&str>) -> &'static str {
    match done_reason {
        Some("length") => "length",
        Some("stop") | None => "stop",
        Some(_) => "stop",
    }
}

// ── Internal helpers ──

/// Convert OpenAI Stop type to Vec<String> for Ollama
fn stop_to_vec(stop: &Option<Stop>) -> Option<Vec<String>> {
    match stop {
        Some(Stop::Single(s)) => Some(vec![s.clone()]),
        Some(Stop::Multiple(v)) => Some(v.clone()),
        None => None,
    }
}

/// Translate OpenAI presence_penalty / frequency_penalty to Ollama repeat_penalty.
///
/// Ollama uses `repeat_penalty` (default 1.1) to control repetition globally.
/// OpenAI uses two separate fields. We combine them by taking the maximum of
/// the two values and mapping it into Ollama's scale:
///   repeat_penalty = 1.0 + max(0, presence_penalty, frequency_penalty)
/// If both are absent or zero, repeat_penalty is left unset (Ollama default).
fn compute_repeat_penalty(
    presence_penalty: Option<f64>,
    frequency_penalty: Option<f64>,
) -> Option<f64> {
    let combined = match (presence_penalty, frequency_penalty) {
        (None, None) => return None,
        (Some(p), None) => p,
        (None, Some(f)) => f,
        (Some(p), Some(f)) => p.max(f),
    };
    if combined <= 0.0 {
        return None;
    }
    Some(1.0 + combined)
}

/// Build Ollama options from common OpenAI parameters
fn build_options(
    temperature: Option<f64>,
    top_p: Option<f64>,
    max_tokens: Option<u32>,
    stop: &Option<Stop>,
    presence_penalty: Option<f64>,
    frequency_penalty: Option<f64>,
) -> Option<OllamaOptions> {
    let repeat_penalty = compute_repeat_penalty(presence_penalty, frequency_penalty);
    if temperature.is_none()
        && top_p.is_none()
        && max_tokens.is_none()
        && stop.is_none()
        && repeat_penalty.is_none()
    {
        return None;
    }
    Some(OllamaOptions {
        temperature,
        top_p,
        num_predict: max_tokens,
        stop: stop_to_vec(stop),
        repeat_penalty,
    })
}

// ── OpenAI -> Ollama conversion ──

/// Convert OpenAI ChatCompletionRequest -> Ollama ChatRequest.
/// Handles multimodal content (images) and tool forwarding.
pub fn chat_request_to_ollama(req: &ChatCompletionRequest, stream: bool) -> OllamaChatRequest {
    let messages: Vec<OllamaChatMessage> = req
        .messages
        .iter()
        .map(|m| {
            let (content, images) = match &m.content {
                None => (String::new(), None),
                Some(MessageContent::Text(s)) => (s.clone(), None),
                Some(MessageContent::Parts(_)) => {
                    let text = m.content.as_ref().unwrap().to_text();
                    let imgs = m.content.as_ref().unwrap().extract_images();
                    let images = if imgs.is_empty() { None } else { Some(imgs) };
                    (text, images)
                }
            };
            OllamaChatMessage {
                role: m.role.clone(),
                content,
                images,
            }
        })
        .collect();

    // Forward tools as raw JSON if present; Ollama accepts the same format.
    let tools = req
        .tools
        .as_ref()
        .and_then(|t| serde_json::to_value(t).ok());

    OllamaChatRequest {
        model: req.model.clone(),
        messages,
        stream,
        options: build_options(
            req.temperature,
            req.top_p,
            req.max_tokens,
            &req.stop,
            req.presence_penalty,
            req.frequency_penalty,
        ),
        tools,
    }
}

/// Convert Ollama chat response -> OpenAI non-streaming response
pub fn ollama_chat_to_openai(
    ollama: &OllamaChatResponse,
    id: &str,
    created: i64,
) -> ChatCompletionResponse {
    let finish_reason = map_finish_reason(ollama.done_reason.as_deref());
    ChatCompletionResponse {
        id: id.to_string(),
        object: "chat.completion".to_string(),
        created,
        model: ollama.model.clone(),
        choices: vec![ChatChoice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_string(),
                content: Some(MessageContent::Text(ollama.message.content.clone())),
            },
            finish_reason: Some(finish_reason.to_string()),
        }],
        usage: Usage {
            prompt_tokens: ollama.prompt_eval_count.unwrap_or(0),
            completion_tokens: ollama.eval_count.unwrap_or(0),
            total_tokens: ollama.prompt_eval_count.unwrap_or(0) + ollama.eval_count.unwrap_or(0),
        },
    }
}

/// Convert OpenAI CompletionRequest -> Ollama GenerateRequest
pub fn completion_request_to_ollama(
    req: &CompletionRequest,
    stream: bool,
) -> OllamaGenerateRequest {
    OllamaGenerateRequest {
        model: req.model.clone(),
        prompt: req.prompt.clone(),
        stream,
        system: None,
        options: build_options(
            req.temperature,
            req.top_p,
            req.max_tokens,
            &req.stop,
            req.presence_penalty,
            req.frequency_penalty,
        ),
    }
}

/// Convert Ollama generate response -> OpenAI non-streaming response
pub fn ollama_generate_to_openai(
    ollama: &OllamaGenerateResponse,
    id: &str,
    created: i64,
) -> CompletionResponse {
    let finish_reason = map_finish_reason(ollama.done_reason.as_deref());
    CompletionResponse {
        id: id.to_string(),
        object: "text_completion".to_string(),
        created,
        model: ollama.model.clone(),
        choices: vec![CompletionChoice {
            index: 0,
            text: ollama.response.clone(),
            finish_reason: Some(finish_reason.to_string()),
        }],
        usage: Usage {
            prompt_tokens: ollama.prompt_eval_count.unwrap_or(0),
            completion_tokens: ollama.eval_count.unwrap_or(0),
            total_tokens: ollama.prompt_eval_count.unwrap_or(0) + ollama.eval_count.unwrap_or(0),
        },
    }
}

/// Convert Ollama model list -> OpenAI models response
pub fn ollama_models_to_openai(tags: &OllamaTagsResponse) -> ModelsResponse {
    ModelsResponse {
        object: "list".to_string(),
        data: tags
            .models
            .iter()
            .map(|m| Model {
                id: m.name.clone(),
                object: "model".to_string(),
                created: 0,
                owned_by: "ollama".to_string(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_chat_req(
        model: &str,
        messages: Vec<ChatMessage>,
        stream: bool,
    ) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: model.to_string(),
            messages,
            stream: Some(stream),
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
        }
    }

    fn make_chat_msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: Some(MessageContent::Text(content.to_string())),
        }
    }

    fn make_ollama_chat_resp(
        content: &str,
        done_reason: Option<&str>,
        prompt_tokens: u32,
        eval_tokens: u32,
    ) -> OllamaChatResponse {
        OllamaChatResponse {
            model: "llama3:8b".to_string(),
            message: OllamaChatMessage {
                role: "assistant".to_string(),
                content: content.to_string(),
                images: None,
            },
            done: true,
            done_reason: done_reason.map(|s| s.to_string()),
            prompt_eval_count: Some(prompt_tokens),
            eval_count: Some(eval_tokens),
        }
    }

    #[test]
    fn chat_request_maps_model_and_messages() {
        let req = make_chat_req("llama3:8b", vec![make_chat_msg("user", "hello")], false);
        let ollama = chat_request_to_ollama(&req, false);
        assert_eq!(ollama.model, "llama3:8b");
        assert_eq!(ollama.messages.len(), 1);
        assert_eq!(ollama.messages[0].role, "user");
        assert_eq!(ollama.messages[0].content, "hello");
        assert!(!ollama.stream);
    }

    #[test]
    fn chat_request_stream_flag_propagated() {
        let req = make_chat_req("m", vec![make_chat_msg("user", "hi")], true);
        let ollama = chat_request_to_ollama(&req, true);
        assert!(ollama.stream);
    }

    #[test]
    fn chat_request_null_content_becomes_empty_string() {
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: None,
            }],
            stream: None,
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
        };
        let ollama = chat_request_to_ollama(&req, false);
        assert_eq!(ollama.messages[0].content, "");
    }

    #[test]
    fn multimodal_content_parts_text_extracted() {
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Parts(vec![ContentPart {
                    part_type: "text".to_string(),
                    text: Some("hello world".to_string()),
                    image_url: None,
                }])),
            }],
            stream: None,
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
        };
        let ollama = chat_request_to_ollama(&req, false);
        assert_eq!(ollama.messages[0].content, "hello world");
        assert!(ollama.messages[0].images.is_none());
    }

    #[test]
    fn multimodal_image_extracted_from_data_uri() {
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Parts(vec![ContentPart {
                    part_type: "image_url".to_string(),
                    text: None,
                    image_url: Some(ImageUrl {
                        url: "data:image/png;base64,iVBORw0KGgo=".to_string(),
                    }),
                }])),
            }],
            stream: None,
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
        };
        let ollama = chat_request_to_ollama(&req, false);
        let images = ollama.messages[0].images.as_ref().unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0], "iVBORw0KGgo=");
    }

    #[test]
    fn ollama_chat_finish_reason_stop() {
        let ollama_resp = make_ollama_chat_resp("hi", Some("stop"), 10, 5);
        let resp = ollama_chat_to_openai(&ollama_resp, "id1", 0);
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn ollama_chat_finish_reason_length() {
        let ollama_resp = make_ollama_chat_resp("hi", Some("length"), 10, 5);
        let resp = ollama_chat_to_openai(&ollama_resp, "id1", 0);
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("length"));
    }

    #[test]
    fn ollama_chat_finish_reason_none_defaults_to_stop() {
        let ollama_resp = make_ollama_chat_resp("hi", None, 10, 5);
        let resp = ollama_chat_to_openai(&ollama_resp, "id1", 0);
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn ollama_chat_finish_reason_unknown_defaults_to_stop() {
        let ollama_resp = make_ollama_chat_resp("hi", Some("timeout"), 10, 5);
        let resp = ollama_chat_to_openai(&ollama_resp, "id1", 0);
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn ollama_chat_usage_tokens_sum() {
        let ollama_resp = make_ollama_chat_resp("hi", Some("stop"), 100, 50);
        let resp = ollama_chat_to_openai(&ollama_resp, "id1", 0);
        assert_eq!(resp.usage.prompt_tokens, 100);
        assert_eq!(resp.usage.completion_tokens, 50);
        assert_eq!(resp.usage.total_tokens, 150);
    }

    #[test]
    fn stop_single_converts_to_vec() {
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![],
            stream: None,
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: Some(Stop::Single("</s>".to_string())),
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
        };
        let ollama = chat_request_to_ollama(&req, false);
        assert_eq!(ollama.options.unwrap().stop, Some(vec!["</s>".to_string()]));
    }

    #[test]
    fn stop_multiple_converts_to_vec() {
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![],
            stream: None,
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: Some(Stop::Multiple(vec![
                "<|end|>".to_string(),
                "</s>".to_string(),
            ])),
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
        };
        let ollama = chat_request_to_ollama(&req, false);
        let stops = ollama.options.unwrap().stop.unwrap();
        assert_eq!(stops.len(), 2);
    }

    #[test]
    fn presence_penalty_translates_to_repeat_penalty() {
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![],
            stream: None,
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: Some(0.5),
            frequency_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
        };
        let ollama = chat_request_to_ollama(&req, false);
        let rp = ollama.options.unwrap().repeat_penalty.unwrap();
        assert!((rp - 1.5).abs() < 1e-9, "expected 1.5, got {rp}");
    }

    #[test]
    fn frequency_penalty_translates_to_repeat_penalty() {
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![],
            stream: None,
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: Some(1.0),
            user: None,
            tools: None,
            tool_choice: None,
        };
        let ollama = chat_request_to_ollama(&req, false);
        let rp = ollama.options.unwrap().repeat_penalty.unwrap();
        assert!((rp - 2.0).abs() < 1e-9, "expected 2.0, got {rp}");
    }

    #[test]
    fn both_penalties_uses_max() {
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![],
            stream: None,
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: Some(0.3),
            frequency_penalty: Some(0.7),
            user: None,
            tools: None,
            tool_choice: None,
        };
        let ollama = chat_request_to_ollama(&req, false);
        let rp = ollama.options.unwrap().repeat_penalty.unwrap();
        // max(0.3, 0.7) = 0.7, so repeat_penalty = 1.7
        assert!((rp - 1.7).abs() < 1e-9, "expected 1.7, got {rp}");
    }

    #[test]
    fn zero_penalties_produce_no_repeat_penalty() {
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![],
            stream: None,
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: Some(0.0),
            frequency_penalty: Some(0.0),
            user: None,
            tools: None,
            tool_choice: None,
        };
        let ollama = chat_request_to_ollama(&req, false);
        // No options because all params are effectively zero/None
        assert!(
            ollama.options.is_none()
                || ollama
                    .options
                    .as_ref()
                    .and_then(|o| o.repeat_penalty)
                    .is_none()
        );
    }

    #[test]
    fn completion_request_maps_model_and_prompt() {
        let req = CompletionRequest {
            model: "codellama".to_string(),
            prompt: "fn main".to_string(),
            stream: Some(false),
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
        };
        let ollama = completion_request_to_ollama(&req, false);
        assert_eq!(ollama.model, "codellama");
        assert_eq!(ollama.prompt, "fn main");
    }

    #[test]
    fn models_list_conversion() {
        let tags = OllamaTagsResponse {
            models: vec![
                OllamaModel {
                    name: "llama3:8b".to_string(),
                    model: None,
                    modified_at: None,
                    size: None,
                    details: None,
                },
                OllamaModel {
                    name: "mistral".to_string(),
                    model: None,
                    modified_at: None,
                    size: None,
                    details: None,
                },
            ],
        };
        let resp = ollama_models_to_openai(&tags);
        assert_eq!(resp.data.len(), 2);
        assert_eq!(resp.data[0].id, "llama3:8b");
        assert_eq!(resp.data[1].id, "mistral");
        assert_eq!(resp.object, "list");
    }

    #[test]
    fn normalize_strips_latest_suffix() {
        assert_eq!(normalize_model_name("llama3.2:latest"), "llama3.2");
        assert_eq!(normalize_model_name("llama3.2"), "llama3.2");
        assert_eq!(normalize_model_name("phi3:mini"), "phi3:mini");
    }

    #[test]
    fn models_match_with_and_without_latest() {
        assert!(models_match("llama3.2:latest", "llama3.2"));
        assert!(models_match("llama3.2", "llama3.2:latest"));
        assert!(models_match("llama3.2:latest", "llama3.2:latest"));
        assert!(models_match("llama3.2", "llama3.2"));
        assert!(!models_match("llama3.2", "llama3.3"));
    }
}

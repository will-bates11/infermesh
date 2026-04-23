use crate::ollama_types::*;
use crate::openai_types::*;

/// Convert OpenAI Stop type to Vec<String> for Ollama
fn stop_to_vec(stop: &Option<Stop>) -> Option<Vec<String>> {
    match stop {
        Some(Stop::Single(s)) => Some(vec![s.clone()]),
        Some(Stop::Multiple(v)) => Some(v.clone()),
        None => None,
    }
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
    if temperature.is_none()
        && top_p.is_none()
        && max_tokens.is_none()
        && stop.is_none()
        && presence_penalty.is_none()
        && frequency_penalty.is_none()
    {
        return None;
    }
    Some(OllamaOptions {
        temperature,
        top_p,
        num_predict: max_tokens,
        stop: stop_to_vec(stop),
        presence_penalty,
        frequency_penalty,
    })
}

/// Convert OpenAI ChatCompletionRequest -> Ollama ChatRequest
pub fn chat_request_to_ollama(req: &ChatCompletionRequest, stream: bool) -> OllamaChatRequest {
    OllamaChatRequest {
        model: req.model.clone(),
        messages: req
            .messages
            .iter()
            .map(|m| OllamaChatMessage {
                role: m.role.clone(),
                content: m.content.clone().unwrap_or_default(),
            })
            .collect(),
        stream,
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

/// Convert Ollama chat response -> OpenAI non-streaming response
pub fn ollama_chat_to_openai(
    ollama: &OllamaChatResponse,
    id: &str,
    created: i64,
) -> ChatCompletionResponse {
    let finish_reason = match ollama.done_reason.as_deref() {
        Some("stop") | None => "stop",
        Some("length") => "length",
        Some(_) => "stop",
    };
    ChatCompletionResponse {
        id: id.to_string(),
        object: "chat.completion".to_string(),
        created,
        model: ollama.model.clone(),
        choices: vec![ChatChoice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_string(),
                content: Some(ollama.message.content.clone()),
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
    let finish_reason = match ollama.done_reason.as_deref() {
        Some("stop") | None => "stop",
        Some("length") => "length",
        Some(_) => "stop",
    };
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
        }
    }

    fn make_chat_msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: Some(content.to_string()),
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
        };
        let ollama = chat_request_to_ollama(&req, false);
        assert_eq!(ollama.messages[0].content, "");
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
        };
        let ollama = chat_request_to_ollama(&req, false);
        let stops = ollama.options.unwrap().stop.unwrap();
        assert_eq!(stops.len(), 2);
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
}

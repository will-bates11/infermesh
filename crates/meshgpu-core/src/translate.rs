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
            total_tokens: ollama.prompt_eval_count.unwrap_or(0)
                + ollama.eval_count.unwrap_or(0),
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
            total_tokens: ollama.prompt_eval_count.unwrap_or(0)
                + ollama.eval_count.unwrap_or(0),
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

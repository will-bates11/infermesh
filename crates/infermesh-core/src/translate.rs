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

/// Convert Ollama tool_call entries into the OpenAI ToolCall format.
/// Returns None when the input is empty or every entry fails to parse.
/// Argument objects are stringified because OpenAI's tool-call format requires
/// it. An `id`/`type` present on the entry is preserved (so a replayed
/// assistant history message keeps the client's original ids); otherwise an id
/// is synthesized from a UUID, since a fresh Ollama response does not emit one.
pub fn ollama_tool_calls_to_openai(raw: Option<&Vec<serde_json::Value>>) -> Option<Vec<ToolCall>> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let calls: Vec<ToolCall> = raw
        .iter()
        .filter_map(|entry| {
            let function = entry.get("function")?;
            let name = function.get("name")?.as_str()?.to_string();
            let arguments = match function.get("arguments") {
                Some(v) => serde_json::to_string(v).ok()?,
                None => "{}".to_string(),
            };
            let id = entry
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("call_{}", uuid::Uuid::new_v4().simple()));
            let call_type = entry
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("function")
                .to_string();
            Some(ToolCall {
                id,
                call_type,
                function: ToolCallFunction { name, arguments },
            })
        })
        .collect();
    if calls.is_empty() { None } else { Some(calls) }
}

/// Parse an Ollama RFC 3339 modified_at timestamp into a Unix epoch second.
/// Returns 0 on parse failure so the OpenAI `created` field is never lost.
pub fn parse_modified_at(modified_at: Option<&str>) -> i64 {
    let Some(s) = modified_at else {
        return 0;
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return 0;
    }
    rfc3339_to_unix(trimmed).unwrap_or(0)
}

fn rfc3339_to_unix(s: &str) -> Option<i64> {
    // The smallest RFC 3339 form we accept looks like
    //   YYYY-MM-DDTHH:MM:SS[.fraction]?(Z|+HH:MM|-HH:MM)
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    let year: i64 = s.get(0..4)?.parse().ok()?;
    if bytes.get(4) != Some(&b'-') {
        return None;
    }
    let month: u32 = s.get(5..7)?.parse().ok()?;
    if bytes.get(7) != Some(&b'-') {
        return None;
    }
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let sep = bytes.get(10)?;
    if *sep != b'T' && *sep != b't' && *sep != b' ' {
        return None;
    }
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    if bytes.get(13) != Some(&b':') {
        return None;
    }
    let minute: u32 = s.get(14..16)?.parse().ok()?;
    if bytes.get(16) != Some(&b':') {
        return None;
    }
    let second: u32 = s.get(17..19)?.parse().ok()?;

    // Skip optional fractional seconds and read the timezone offset.
    let mut idx = 19;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        while bytes.get(idx).is_some_and(|c| c.is_ascii_digit()) {
            idx += 1;
        }
    }
    let tz = s.get(idx..)?;
    let offset_secs: i64 = match tz {
        "Z" | "z" => 0,
        offset if offset.len() == 6 => {
            let sign = match offset.as_bytes()[0] {
                b'+' => 1i64,
                b'-' => -1i64,
                _ => return None,
            };
            let h: i64 = offset.get(1..3)?.parse().ok()?;
            let m: i64 = offset.get(4..6)?.parse().ok()?;
            if offset.as_bytes()[3] != b':' {
                return None;
            }
            sign * (h * 3600 + m * 60)
        }
        _ => return None,
    };

    let utc_secs = days_from_civil(year, month, day)? * 86_400
        + (hour as i64) * 3600
        + (minute as i64) * 60
        + (second as i64);
    Some(utc_secs - offset_secs)
}

/// Howard Hinnant's days-from-civil algorithm. Returns the number of days
/// since 1970-01-01 for the given calendar date, valid for years
/// roughly -1_000_000 .. 1_000_000.
fn days_from_civil(y: i64, m: u32, d: u32) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let m_idx = if m > 2 { m as i64 - 3 } else { m as i64 + 9 };
    let doy = (153 * m_idx + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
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

/// Build the upstream `stream_options` payload when the client requested
/// usage on a streaming request. Only emitted for streaming requests with
/// `include_usage == true`, mirroring how OpenAI-compatible servers gate the
/// final usage chunk. Carried as raw JSON; the Ollama backend ignores it.
fn forward_stream_options(
    stream: bool,
    stream_options: &Option<StreamOptions>,
) -> Option<serde_json::Value> {
    let include_usage = stream_options
        .as_ref()
        .and_then(|o| o.include_usage)
        .unwrap_or(false);
    if stream && include_usage {
        Some(serde_json::json!({ "include_usage": true }))
    } else {
        None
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
                // Preserve a prior assistant turn's tool calls so multi-turn
                // tool conversations keep their history when replayed.
                tool_calls: openai_tool_calls_to_ollama(m.tool_calls.as_deref()),
                // Carry a tool result's name/id through so both backends can
                // re-link the result to the call that produced it.
                tool_name: m.name.clone(),
                tool_call_id: m.tool_call_id.clone(),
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
        // Carried for backends that understand it (the OpenAI-compatible
        // backend); the Ollama backend has no tool_choice concept.
        tool_choice: req.tool_choice.clone(),
        stream_options: forward_stream_options(stream, &req.stream_options),
    }
}

/// Convert OpenAI `ToolCall`s into Ollama's message `tool_calls` shape
/// (`[{function:{name, arguments}}]`). OpenAI stringifies `arguments`; Ollama
/// expects the object, so we parse it back (falling back to the raw string if
/// it is not valid JSON). Returns None when there are no tool calls.
///
/// The originating `id` and `type` are preserved as extra keys on each entry.
/// Ollama ignores them, but keeping them lets [`ollama_tool_calls_to_openai`]
/// re-emit an assistant history message with the client's original ids rather
/// than freshly synthesized ones, so a downstream OpenAI-compatible backend
/// can match tool results to their calls.
pub fn openai_tool_calls_to_ollama(calls: Option<&[ToolCall]>) -> Option<Vec<serde_json::Value>> {
    let calls = calls?;
    if calls.is_empty() {
        return None;
    }
    let out: Vec<serde_json::Value> = calls
        .iter()
        .map(|c| {
            let arguments = serde_json::from_str::<serde_json::Value>(&c.function.arguments)
                .unwrap_or_else(|_| serde_json::Value::String(c.function.arguments.clone()));
            serde_json::json!({
                "id": c.id,
                "type": c.call_type,
                "function": { "name": c.function.name, "arguments": arguments }
            })
        })
        .collect();
    Some(out)
}

/// Convert Ollama chat response -> OpenAI non-streaming response
pub fn ollama_chat_to_openai(
    ollama: &OllamaChatResponse,
    id: &str,
    created: i64,
) -> ChatCompletionResponse {
    let finish_reason = map_finish_reason(ollama.done_reason.as_deref());
    let tool_calls = ollama_tool_calls_to_openai(ollama.message.tool_calls.as_ref());
    // OpenAI omits `content` entirely when the model is returning tool calls
    // instead of text; passing an empty string would mislead callers.
    let content = if tool_calls.is_some() && ollama.message.content.is_empty() {
        None
    } else {
        Some(MessageContent::Text(ollama.message.content.clone()))
    };
    let finish_reason = if tool_calls.is_some() {
        "tool_calls"
    } else {
        finish_reason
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
                content,
                tool_calls,
                tool_call_id: None,
                name: None,
            },
            finish_reason: Some(finish_reason.to_string()),
        }],
        usage: Usage {
            prompt_tokens: ollama.prompt_eval_count.unwrap_or(0),
            completion_tokens: ollama.eval_count.unwrap_or(0),
            // saturating_add: these counts come from an untrusted peer on the
            // mesh path, so their sum must not overflow u32.
            total_tokens: ollama
                .prompt_eval_count
                .unwrap_or(0)
                .saturating_add(ollama.eval_count.unwrap_or(0)),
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
        // The handler rejects multi-element batch prompts with a 400, so by
        // here this is a single prompt; default to empty defensively.
        prompt: req.prompt.as_single().unwrap_or_default().to_string(),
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
        stream_options: forward_stream_options(stream, &req.stream_options),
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
            // saturating_add: these counts come from an untrusted peer on the
            // mesh path, so their sum must not overflow u32.
            total_tokens: ollama
                .prompt_eval_count
                .unwrap_or(0)
                .saturating_add(ollama.eval_count.unwrap_or(0)),
        },
    }
}

/// Convert Ollama model list -> OpenAI models response. `created` is parsed
/// from each model's `modified_at` timestamp; falls back to 0 if absent.
pub fn ollama_models_to_openai(tags: &OllamaTagsResponse) -> ModelsResponse {
    ModelsResponse {
        object: "list".to_string(),
        data: tags
            .models
            .iter()
            .map(|m| Model {
                id: m.name.clone(),
                object: "model".to_string(),
                created: parse_modified_at(m.modified_at.as_deref()),
                owned_by: "ollama".to_string(),
                infermesh: None,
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
            stream_options: None,
        }
    }

    fn make_chat_msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: Some(MessageContent::Text(content.to_string())),
            tool_calls: None,
            tool_call_id: None,
            name: None,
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
                tool_calls: None,
                tool_name: None,
                tool_call_id: None,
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
                tool_calls: None,
                tool_call_id: None,
                name: None,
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
            stream_options: None,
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
                tool_calls: None,
                tool_call_id: None,
                name: None,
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
            stream_options: None,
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
                tool_calls: None,
                tool_call_id: None,
                name: None,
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
            stream_options: None,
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
    fn chat_total_tokens_saturates_on_untrusted_peer_counts() {
        // On the mesh path these counts come from a remote peer. Their sum
        // must saturate, not overflow u32 (which panicked in debug / wrapped
        // in release before the fix).
        let ollama_resp = make_ollama_chat_resp("hi", Some("stop"), u32::MAX, 100);
        let resp = ollama_chat_to_openai(&ollama_resp, "id1", 0);
        assert_eq!(resp.usage.prompt_tokens, u32::MAX);
        assert_eq!(resp.usage.completion_tokens, 100);
        assert_eq!(resp.usage.total_tokens, u32::MAX);
    }

    #[test]
    fn completion_total_tokens_saturates_on_untrusted_peer_counts() {
        let ollama = OllamaGenerateResponse {
            model: "m".to_string(),
            response: "x".to_string(),
            done: true,
            done_reason: Some("stop".to_string()),
            prompt_eval_count: Some(u32::MAX),
            eval_count: Some(7),
        };
        let resp = ollama_generate_to_openai(&ollama, "id1", 0);
        assert_eq!(resp.usage.total_tokens, u32::MAX);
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
            stream_options: None,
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
            stream_options: None,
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
            stream_options: None,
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
            stream_options: None,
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
            stream_options: None,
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
            stream_options: None,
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
            prompt: Prompt::Single("fn main".to_string()),
            stream: Some(false),
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            stream_options: None,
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

    #[test]
    fn parse_modified_at_utc_epoch_origin() {
        assert_eq!(parse_modified_at(Some("1970-01-01T00:00:00Z")), 0);
    }

    #[test]
    fn parse_modified_at_with_zulu() {
        // 2024-01-15T12:34:56Z
        let t = parse_modified_at(Some("2024-01-15T12:34:56Z"));
        assert_eq!(t, 1_705_322_096);
    }

    #[test]
    fn parse_modified_at_with_offset() {
        // 2024-01-15T12:34:56+02:00 == 10:34:56 UTC == 1_705_314_896
        let t = parse_modified_at(Some("2024-01-15T12:34:56+02:00"));
        assert_eq!(t, 1_705_314_896);
    }

    #[test]
    fn parse_modified_at_with_fractional_seconds() {
        let t = parse_modified_at(Some("2024-01-15T12:34:56.789Z"));
        assert_eq!(t, 1_705_322_096);
    }

    #[test]
    fn parse_modified_at_missing_returns_zero() {
        assert_eq!(parse_modified_at(None), 0);
    }

    #[test]
    fn parse_modified_at_garbage_returns_zero() {
        assert_eq!(parse_modified_at(Some("not a date")), 0);
        assert_eq!(parse_modified_at(Some("2024-99-99T00:00:00Z")), 0);
        assert_eq!(parse_modified_at(Some("")), 0);
    }

    #[test]
    fn models_list_created_from_modified_at() {
        let tags = OllamaTagsResponse {
            models: vec![OllamaModel {
                name: "phi3:mini".to_string(),
                model: None,
                modified_at: Some("2024-01-15T12:34:56Z".to_string()),
                size: None,
                details: None,
            }],
        };
        let resp = ollama_models_to_openai(&tags);
        assert_eq!(resp.data[0].created, 1_705_322_096);
    }

    #[test]
    fn tool_calls_converted_with_stringified_arguments() {
        let raw = vec![serde_json::json!({
            "function": {
                "name": "get_weather",
                "arguments": {"location": "Paris"}
            }
        })];
        let calls = ollama_tool_calls_to_openai(Some(&raw)).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_type, "function");
        assert_eq!(calls[0].function.name, "get_weather");
        assert_eq!(calls[0].function.arguments, "{\"location\":\"Paris\"}");
        assert!(calls[0].id.starts_with("call_"));
    }

    #[test]
    fn tool_calls_empty_returns_none() {
        assert!(ollama_tool_calls_to_openai(None).is_none());
        let empty: Vec<serde_json::Value> = vec![];
        assert!(ollama_tool_calls_to_openai(Some(&empty)).is_none());
    }

    #[test]
    fn tool_choice_forwarded_to_ollama_request() {
        let mut req = make_chat_req("m", vec![make_chat_msg("user", "hi")], false);
        let choice = serde_json::json!({"type": "function", "function": {"name": "f"}});
        req.tool_choice = Some(choice.clone());
        let ollama = chat_request_to_ollama(&req, false);
        assert_eq!(ollama.tool_choice, Some(choice));
    }

    #[test]
    fn tool_choice_absent_stays_none() {
        let req = make_chat_req("m", vec![make_chat_msg("user", "hi")], false);
        let ollama = chat_request_to_ollama(&req, false);
        assert!(ollama.tool_choice.is_none());
    }

    #[test]
    fn assistant_tool_calls_history_translated_to_ollama_shape() {
        let assistant = ChatMessage {
            role: "assistant".to_string(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".to_string(),
                call_type: "function".to_string(),
                function: ToolCallFunction {
                    name: "get_weather".to_string(),
                    // OpenAI sends arguments as a JSON string.
                    arguments: "{\"location\":\"Paris\"}".to_string(),
                },
            }]),
            tool_call_id: None,
            name: None,
        };
        let req = make_chat_req("m", vec![assistant], false);
        let ollama = chat_request_to_ollama(&req, false);
        let calls = ollama.messages[0]
            .tool_calls
            .as_ref()
            .expect("assistant tool-call history must be preserved");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        // arguments parsed back into an object (not the raw string).
        assert_eq!(calls[0]["function"]["arguments"]["location"], "Paris");
    }

    #[test]
    fn user_message_without_tool_calls_stays_none() {
        let req = make_chat_req("m", vec![make_chat_msg("user", "hi")], false);
        let ollama = chat_request_to_ollama(&req, false);
        assert!(ollama.messages[0].tool_calls.is_none());
    }

    #[test]
    fn stream_options_forwarded_for_streaming_usage_request() {
        let mut req = make_chat_req("m", vec![make_chat_msg("user", "hi")], true);
        req.stream_options = Some(StreamOptions {
            include_usage: Some(true),
        });
        let ollama = chat_request_to_ollama(&req, true);
        assert_eq!(
            ollama.stream_options,
            Some(serde_json::json!({ "include_usage": true }))
        );
    }

    #[test]
    fn stream_options_not_forwarded_unless_streaming_with_include_usage() {
        // include_usage = false
        let mut req = make_chat_req("m", vec![make_chat_msg("user", "hi")], true);
        req.stream_options = Some(StreamOptions {
            include_usage: Some(false),
        });
        assert!(chat_request_to_ollama(&req, true).stream_options.is_none());

        // streaming but no stream_options at all
        let req2 = make_chat_req("m", vec![make_chat_msg("user", "hi")], true);
        assert!(chat_request_to_ollama(&req2, true).stream_options.is_none());

        // include_usage = true but the request is non-streaming
        let mut req3 = make_chat_req("m", vec![make_chat_msg("user", "hi")], false);
        req3.stream_options = Some(StreamOptions {
            include_usage: Some(true),
        });
        assert!(
            chat_request_to_ollama(&req3, false)
                .stream_options
                .is_none()
        );
    }

    #[test]
    fn completion_stream_options_forwarded() {
        let req = CompletionRequest {
            model: "m".to_string(),
            prompt: Prompt::Single("hi".to_string()),
            stream: Some(true),
            temperature: None,
            top_p: None,
            n: None,
            max_tokens: None,
            stop: None,
            presence_penalty: None,
            frequency_penalty: None,
            user: None,
            stream_options: Some(StreamOptions {
                include_usage: Some(true),
            }),
        };
        let ollama = completion_request_to_ollama(&req, true);
        assert_eq!(
            ollama.stream_options,
            Some(serde_json::json!({ "include_usage": true }))
        );
    }

    #[test]
    fn assistant_tool_calls_round_trip_preserves_name_and_arguments() {
        // OpenAI -> Ollama (this fix) -> OpenAI (existing path) must be lossless.
        let original = ToolCall {
            id: "x".to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: "f".to_string(),
                arguments: "{\"a\":1}".to_string(),
            },
        };
        let ollama = openai_tool_calls_to_ollama(Some(&[original])).unwrap();
        let back = ollama_tool_calls_to_openai(Some(&ollama)).unwrap();
        assert_eq!(back[0].function.name, "f");
        assert_eq!(back[0].function.arguments, "{\"a\":1}");
        // The original id/type survive the round trip (not re-synthesized), so
        // a replayed assistant history keeps ids that tool results reference.
        assert_eq!(back[0].id, "x");
        assert_eq!(back[0].call_type, "function");
    }

    #[test]
    fn tool_calls_malformed_entries_filtered() {
        let raw = vec![
            serde_json::json!({"wrong": "shape"}),
            serde_json::json!({"function": {"name": "ok"}}),
        ];
        let calls = ollama_tool_calls_to_openai(Some(&raw)).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "ok");
        assert_eq!(calls[0].function.arguments, "{}");
    }

    #[test]
    fn ollama_chat_with_tool_calls_sets_finish_tool_calls() {
        let resp = OllamaChatResponse {
            model: "llama3:8b".to_string(),
            message: OllamaChatMessage {
                role: "assistant".to_string(),
                content: String::new(),
                images: None,
                tool_calls: Some(vec![serde_json::json!({
                    "function": {"name": "f", "arguments": {}}
                })]),
                tool_name: None,
                tool_call_id: None,
            },
            done: true,
            done_reason: Some("stop".to_string()),
            prompt_eval_count: Some(10),
            eval_count: Some(5),
        };
        let openai = ollama_chat_to_openai(&resp, "id1", 0);
        assert_eq!(
            openai.choices[0].finish_reason.as_deref(),
            Some("tool_calls")
        );
        let tool_calls = openai.choices[0].message.tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 1);
        // Content should be omitted when only tool calls are returned.
        assert!(openai.choices[0].message.content.is_none());
    }
}

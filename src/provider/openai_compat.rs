//! OpenAI Chat Completions compatible provider.
//!
//! One implementation covers OpenAI, xAI, Groq, Cerebras, OpenRouter,
//! Mistral, DeepSeek, MiniMax, HuggingFace, Kimi, and any other provider
//! that implements the OpenAI Chat Completions API.
//!
//! Behavioral differences are handled via `OpenAiCompat` flags in ModelConfig.

use super::model::{MaxTokensField, ModelConfig, OpenAiCompat};
use super::tool_args::finalize_tool_arguments;
use super::traits::*;
use super::ApiProtocol;
use crate::types::*;
use futures::StreamExt;
use serde::Deserialize;
use tokio::sync::mpsc;
use tracing::{debug, warn};

pub struct OpenAiCompatProvider;

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl StreamProvider for OpenAiCompatProvider {
    fn protocol(&self) -> Option<crate::provider::ApiProtocol> {
        Some(crate::provider::ApiProtocol::OpenAiCompletions)
    }

    async fn stream(
        &self,
        config: StreamConfig,
        tx: mpsc::UnboundedSender<StreamEvent>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Message, ProviderError> {
        let model_config = config.model_config.as_ref().ok_or_else(|| {
            ProviderError::Other("ModelConfig required for OpenAI provider".into())
        })?;
        let compat = model_config.compat.as_ref().cloned().unwrap_or_default();
        let redactor = Redactor::for_config(&config);

        let base_url = &model_config.base_url;
        let url = format!("{}/chat/completions", base_url);

        let body = build_request_body(&config, model_config, &compat);
        debug!(
            "OpenAI compat request: model={} url={}",
            config.model,
            redactor.redact(&url)
        );

        let client = super::http_client()?;
        let mut request = client
            .post(&url)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", config.api_key));

        // Add any extra headers from model config
        for (k, v) in &model_config.headers {
            request = request.header(k, v);
        }

        let request = request.json(&body);

        let mut es = super::sse::open_event_source(request)?;

        let mut content: Vec<Content> = Vec::new();
        let mut usage = Usage::default();
        let mut stop_reason = StopReason::Stop;
        let mut saw_finish_reason = false;
        let mut tool_call_buffers: Vec<ToolCallBuffer> = Vec::new();
        // The refusal text streamed in `delta.refusal`, once any arrived.
        let mut refusal: Option<String> = None;
        // The turn's `reasoning_details`, joined as they stream, when they
        // are kept for replay (`replays_reasoning_details`).
        let details_origin = reasoning_details_origin(&config, model_config, &compat);
        let mut reasoning_details: Vec<serde_json::Value> = Vec::new();

        let _ = tx.send(StreamEvent::Start);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    es.close();
                    return Err(ProviderError::Cancelled);
                }
                event = es.next() => {
                    match event {
                        None => break,
                        Some(Ok(reqwest_eventsource::Event::Open)) => {}
                        Some(Ok(reqwest_eventsource::Event::Message(msg))) => {
                            if msg.data == "[DONE]" {
                                break;
                            }

                            let chunk: OpenAiChunk = match serde_json::from_str(&msg.data) {
                                Ok(c) => c,
                                Err(e) => {
                                    debug!(
                                        "Failed to parse OpenAI chunk: {} data={}",
                                        redactor.redact(&e.to_string()),
                                        truncate_body(&redactor.redact(&msg.data))
                                    );
                                    continue;
                                }
                            };

                            // A failure reported inside the stream: never a
                            // finished (truncated) answer.
                            if chunk.error.is_some() {
                                let err = classify_sse_error_event_redacted(&msg.data, &redactor);
                                warn!("OpenAI-compatible stream error: {}", err);
                                return Err(err);
                            }

                            // Process usage
                            if let Some(u) = &chunk.usage {
                                usage = usage_from_openai(u);
                            }

                            for choice in &chunk.choices {
                                let delta = &choice.delta;

                                if details_origin.is_some() {
                                    join_reasoning_details(
                                        &mut reasoning_details,
                                        delta.reasoning_details.as_ref(),
                                    );
                                }

                                // Handle reasoning/thinking content
                                let reasoning = delta.reasoning_text();
                                if let Some(reasoning_text) = reasoning.as_deref() {
                                    // Find or create thinking block
                                    let thinking_idx = content.iter().position(|c| matches!(c, Content::Thinking { .. }));
                                    let idx = match thinking_idx {
                                        Some(i) => i,
                                        None => {
                                            content.push(Content::thinking(String::new()));
                                            content.len() - 1
                                        }
                                    };
                                    if let Some(Content::Thinking { thinking, .. }) = content.get_mut(idx) {
                                        thinking.push_str(reasoning_text);
                                    }
                                    let _ = tx.send(StreamEvent::ThinkingDelta {
                                        content_index: idx,
                                        delta: reasoning_text.to_string(),
                                    });
                                }

                                // Handle text content. A refusal
                                // (`delta.refusal`, openai-python
                                // `ChoiceDelta.refusal`) is the model's own
                                // explanation: kept as the turn's text, and
                                // recorded for the stop reason below.
                                if let Some(text) = &delta.refusal {
                                    refusal.get_or_insert_with(String::new).push_str(text);
                                }
                                for text in [&delta.content, &delta.refusal].into_iter().flatten() {
                                    let text_idx = content.iter().position(|c| matches!(c, Content::Text { .. }));
                                    let idx = match text_idx {
                                        Some(i) => i,
                                        None => {
                                            content.push(Content::Text { text: String::new() });
                                            content.len() - 1
                                        }
                                    };
                                    if let Some(Content::Text { text: t }) = content.get_mut(idx) {
                                        t.push_str(text);
                                    }
                                    let _ = tx.send(StreamEvent::TextDelta {
                                        content_index: idx,
                                        delta: text.clone(),
                                    });
                                }

                                // Handle tool calls
                                if let Some(tool_calls) = &delta.tool_calls {
                                    for tc in tool_calls {
                                        let tc_index = tc.index as usize;
                                        while tool_call_buffers.len() <= tc_index {
                                            tool_call_buffers.push(ToolCallBuffer::default());
                                        }
                                        let buf = &mut tool_call_buffers[tc_index];
                                        if let Some(id) = &tc.id {
                                            buf.id = id.clone();
                                        }
                                        if let Some(f) = &tc.function {
                                            if let Some(name) = &f.name {
                                                buf.name.clone_from(name);
                                                let _ = tx.send(StreamEvent::ToolCallStart {
                                                    content_index: content.len() + tc_index,
                                                    id: buf.id.clone(),
                                                    name: name.clone(),
                                                });
                                            }
                                            if let Some(args) = &f.arguments {
                                                buf.arguments.push_str(args);
                                                let _ = tx.send(StreamEvent::ToolCallDelta {
                                                    content_index: content.len() + tc_index,
                                                    delta: args.clone(),
                                                });
                                            }
                                        }
                                    }
                                }

                                // Handle finish reason
                                if let Some(reason) = &choice.finish_reason {
                                    saw_finish_reason = true;
                                    stop_reason = match reason.as_str() {
                                        "stop" => StopReason::Stop,
                                        "length" => StopReason::Length,
                                        "tool_calls" => StopReason::ToolUse,
                                        // A safety cut, not a size limit or a
                                        // normal end: report it as such.
                                        "content_filter" => StopReason::Refusal,
                                        // The stream failed; without an error
                                        // object there is nothing more to say.
                                        "error" => {
                                            return Err(ProviderError::Api(format!(
                                                "stream ended with finish_reason \"error\": {}",
                                                truncate_body(&redactor.redact(&msg.data))
                                            )))
                                        }
                                        _ => StopReason::Stop,
                                    };
                                }
                            }
                        }
                        // Some providers (e.g. MiniMax) close the connection
                        // without the OpenAI-standard `data: [DONE]` terminator.
                        // If a finish_reason was already received, the response
                        // is complete — treat as clean EOF. (This eventsource
                        // surfaces a body close as StreamEnded; an I/O failure
                        // mid-body surfaces as Transport instead.) A
                        // StreamEnded with NO finish_reason is truncation and
                        // stays an error — a retryable one since #83, since a
                        // well-framed body carrying a truncated payload is
                        // usually a transient gateway fault.
                        Some(Err(reqwest_eventsource::Error::StreamEnded)) if saw_finish_reason => {
                            debug!("provider closed stream without [DONE] after finish_reason");
                            break;
                        }
                        Some(Err(e)) => {
                            let provider_err = classify_eventsource_error_redacted(e, &redactor).await;
                            warn!("OpenAI SSE error: {}", provider_err);
                            return Err(provider_err);
                        }
                    }
                }
            }
        }

        // Finalize tool calls. A slot no delta ever touched (an index the
        // stream skipped — some gateways count from 1) is not a call: emitted,
        // it would carry no id or name and break the next request.
        for buf in tool_call_buffers
            .iter()
            .filter(|b| !(b.id.is_empty() && b.name.is_empty() && b.arguments.is_empty()))
        {
            let args = finalize_tool_arguments(&buf.name, &buf.arguments);
            content.push(Content::ToolCall {
                provider_metadata: None,
                id: buf.id.clone(),
                name: buf.name.clone(),
                arguments: args,
            });
            let _ = tx.send(StreamEvent::ToolCallEnd {
                content_index: content.len() - 1,
            });
        }

        // Structured reasoning goes on the turn's thinking block, to be sent
        // back as received. No block yet (encrypted data only): a new empty
        // one at the end, after the tool calls, so no index already sent in
        // an event moves — its place does not matter, the request carries
        // reasoning per message.
        if let Some(stored) = details_origin
            .as_deref()
            .and_then(|origin| stored_reasoning_details(&reasoning_details, origin))
        {
            if !content
                .iter()
                .any(|c| matches!(c, Content::Thinking { .. }))
            {
                content.push(Content::thinking(String::new()));
            }
            if let Some(Content::Thinking {
                redacted,
                redacted_protocol,
                ..
            }) = content
                .iter_mut()
                .find(|c| matches!(c, Content::Thinking { .. }))
            {
                *redacted = Some(stored);
                *redacted_protocol = Some(ApiProtocol::OpenAiCompletions);
            }
        }

        // Tool calls make this a ToolUse turn — unless the output hit the
        // token limit. `finish_reason: "length"` mid-arguments is how a call
        // ends up with unparsed arguments, and Length is the signal a caller
        // needs to see; the loop still answers every tool call either way.
        // A refusal arrives with `finish_reason: "stop"`; it is the more
        // specific verdict, and nothing (Stop, ToolUse) overrides it.
        if refusal.is_some() {
            warn!("OpenAI: the model declined the request (refusal)");
            stop_reason = StopReason::Refusal;
        }
        if !tool_call_buffers.is_empty()
            && !matches!(stop_reason, StopReason::Length | StopReason::Refusal)
        {
            stop_reason = StopReason::ToolUse;
        }
        // Same wording as the Responses API path
        // (`ResponsesStreamState::error_message`).
        let error_message = match refusal.as_deref() {
            Some("") => Some("Request declined by the model (refusal)".to_string()),
            Some(text) => Some(format!("Request declined by the model (refusal): {text}")),
            None => (stop_reason == StopReason::Refusal).then(|| {
                "Response stopped by the content filter (finish_reason: content_filter)".to_string()
            }),
        };

        let message = Message::Assistant {
            content,
            stop_reason,
            model: config.model.clone(),
            provider: model_config.provider.clone(),
            usage,
            timestamp: now_ms(),
            error_message,
        };

        let _ = tx.send(StreamEvent::Done {
            message: message.clone(),
        });
        Ok(message)
    }
}

/// The key a turn's kept `reasoning_details` are stored under, beside
/// [`ORIGIN_KEY`], in its thinking block's `redacted` JSON.
const DETAILS_KEY: &str = "reasoning_details";

/// Where this request's `reasoning_details` are kept from and replayed to
/// (endpoint and model id), when the compat keeps them at all.
fn reasoning_details_origin(
    config: &StreamConfig,
    model_config: &ModelConfig,
    compat: &OpenAiCompat,
) -> Option<String> {
    if !compat.replays_reasoning_details {
        return None;
    }
    super::responses_request::endpoint_origin(&model_config.base_url, &config.model)
}

/// Adds one chunk's `reasoning_details` to the turn's. An entry continues
/// an earlier one (a streamed fragment) when both have the same `type` and
/// the same numeric `index` — the latest such entry, so interleaved indexes
/// still join — or, without an `index`, when the last entry has the same
/// `type` and no `index` either. Its `text`, `summary`, `data` and
/// `signature` are appended and any other field the earlier one lacks is
/// taken. Anything else starts a new entry, so entries keep the order they
/// first arrived in. Entries that are not objects are dropped.
fn join_reasoning_details(kept: &mut Vec<serde_json::Value>, chunk: Option<&serde_json::Value>) {
    const JOINED: &[&str] = &["text", "summary", "data", "signature"];
    let entries = chunk.and_then(|c| c.as_array()).into_iter().flatten();
    for entry in entries {
        let Some(new) = entry.as_object() else {
            continue;
        };
        let kind = new.get("type");
        let index = new.get("index").filter(|i| i.is_number());
        let same = |have: &serde_json::Value| {
            have.get("type") == kind && have.get("index").filter(|i| i.is_number()) == index
        };
        let at = match index {
            Some(_) => kept.iter().rposition(same),
            None => kept.len().checked_sub(1).filter(|&last| same(&kept[last])),
        };
        let Some(earlier) = at.and_then(|at| kept[at].as_object_mut()) else {
            kept.push(entry.clone());
            continue;
        };
        for (key, value) in new {
            match (earlier.get_mut(key), value) {
                (Some(serde_json::Value::String(have)), serde_json::Value::String(more))
                    if JOINED.contains(&key.as_str()) =>
                {
                    have.push_str(more);
                }
                (Some(have), _) if !have.is_null() => {}
                _ => {
                    earlier.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

/// A turn's `reasoning_details` as stored on its thinking block, or `None`
/// when a plain reasoning string carries all of it (only unsigned
/// `reasoning.text` entries) or when it cannot be sent back (encrypted data
/// streamed as `[REDACTED]`).
fn stored_reasoning_details(details: &[serde_json::Value], origin: &str) -> Option<String> {
    let text = |entry: &serde_json::Value, key: &str| {
        entry.get(key).and_then(|v| v.as_str()).map(str::to_owned)
    };
    let plain = |entry: &serde_json::Value| {
        text(entry, "type").as_deref() == Some("reasoning.text")
            && text(entry, "signature").is_none_or(|s| s.is_empty())
    };
    if details.iter().all(plain) {
        return None;
    }
    if details
        .iter()
        .any(|e| text(e, "data").is_some_and(|data| data.contains("[REDACTED]")))
    {
        debug!("OpenAI compat: reasoning_details with redacted data are not kept for replay");
        return None;
    }
    Some(
        serde_json::json!({
            DETAILS_KEY: details,
            super::responses_stream::ORIGIN_KEY: origin,
        })
        .to_string(),
    )
}

/// Stored `reasoning_details` read back for a request to `origin`: the
/// entries as received, or `None` when they came from elsewhere.
fn replayed_reasoning_details(stored: &str, origin: &str) -> Option<Vec<serde_json::Value>> {
    let mut stored: serde_json::Value = serde_json::from_str(stored).ok()?;
    if stored.get(super::responses_stream::ORIGIN_KEY)?.as_str()? != origin {
        return None;
    }
    match stored.get_mut(DETAILS_KEY)?.take() {
        serde_json::Value::Array(details) => Some(details),
        _ => None,
    }
}

#[derive(Default)]
struct ToolCallBuffer {
    id: String,
    name: String,
    arguments: String,
}

/// The top-level request fields this provider writes: never taken from
/// `ModelConfig::extra_body`, on any request. Also `n`: the stream reader
/// folds every choice into one message, so two completions would be merged.
///
/// A new top-level key written by `build_request_body` must be added here
/// and to the list on `ModelConfig::extra_body` (`tests/extra_body_test.rs`
/// fails otherwise).
const EXTRA_BODY_RESERVED: &[&str] = &[
    "model",
    "stream",
    "stream_options",
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "thinking",
    "tools",
    "prompt_cache_key",
    "response_format",
    "reasoning_effort",
    "temperature",
    "n",
];

fn build_request_body(
    config: &StreamConfig,
    model_config: &ModelConfig,
    compat: &OpenAiCompat,
) -> serde_json::Value {
    let mut messages: Vec<serde_json::Value> = Vec::new();

    // System prompt
    if !config.system_prompt.is_empty() {
        let role = if compat.supports_developer_role {
            "developer"
        } else {
            "system"
        };
        messages.push(serde_json::json!({
            "role": role,
            "content": config.system_prompt,
        }));
    }

    // DeepSeek thinking mode with tools: every earlier assistant turn's
    // reasoning must go back as `reasoning_content`, or the request is a 400.
    // Without tools DeepSeek ignores it, so it is only sent when it matters.
    let replay_reasoning = compat.replays_reasoning_content && !config.tools.is_empty();
    // OpenRouter: a turn's structured reasoning goes back as received, to
    // the endpoint and model it came from, on requests with tools.
    let details_origin =
        reasoning_details_origin(config, model_config, compat).filter(|_| !config.tools.is_empty());

    // Images from tool results, sent in a user message after the tool
    // messages: a `tool` message may carry only text (OpenAI answers 400,
    // DeepSeek drops the image silently).
    let mut tool_images: Vec<serde_json::Value> = Vec::new();

    for msg in &config.messages {
        if !matches!(msg, Message::ToolResult { .. }) {
            push_tool_images(&mut messages, &mut tool_images, compat);
        }
        if !matches!(msg, Message::ToolResult { .. } | Message::Assistant { .. }) {
            maybe_insert_assistant_after_tool_results(&mut messages, compat);
        }

        match msg {
            Message::User { content, .. } => {
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": content_to_openai(content),
                }));
            }
            Message::Assistant { content, .. } => {
                let mut parts: Vec<serde_json::Value> = Vec::new();
                let mut tool_calls: Vec<serde_json::Value> = Vec::new();
                let mut reasoning = String::new();
                let mut details: Vec<serde_json::Value> = Vec::new();

                for c in content {
                    match c {
                        // A block holding structured reasoning: the blocks
                        // themselves where they came from, and nothing
                        // anywhere else — their text alone is not what the
                        // model that signed them expects.
                        Content::Thinking { .. }
                            if compat.replays_reasoning_details
                                && c.redacted_for(ApiProtocol::OpenAiCompletions).is_some() =>
                        {
                            let stored = c.redacted_for(ApiProtocol::OpenAiCompletions);
                            if let Some(kept) = stored.zip(details_origin.as_deref()).and_then(
                                |(stored, origin)| replayed_reasoning_details(stored, origin),
                            ) {
                                details.extend(kept);
                            }
                        }
                        Content::Thinking { thinking, .. } if replay_reasoning => {
                            reasoning.push_str(thinking);
                        }
                        Content::Text { text } if text.is_empty() => {}
                        Content::Text { text } => {
                            parts.push(serde_json::json!({"type": "text", "text": text}));
                        }
                        Content::ToolCall {
                            id,
                            name,
                            arguments,
                            ..
                        } => {
                            tool_calls.push(serde_json::json!({
                                "id": id,
                                "type": "function",
                                "function": {"name": name, "arguments": arguments.to_string()},
                            }));
                        }
                        _ => {}
                    }
                }

                let mut msg_obj = serde_json::json!({"role": "assistant"});
                if !parts.is_empty() {
                    msg_obj["content"] = serde_json::json!(parts);
                }
                if !details.is_empty() {
                    msg_obj["reasoning_details"] = serde_json::json!(details);
                } else if !reasoning.is_empty() {
                    msg_obj["reasoning_content"] = serde_json::json!(reasoning);
                }
                if !tool_calls.is_empty() {
                    msg_obj["tool_calls"] = serde_json::json!(tool_calls);
                }
                messages.push(msg_obj);
            }
            Message::ToolResult {
                tool_call_id,
                tool_name,
                content,
                ..
            } => {
                // Every text block in one plain string; images go after the
                // tool messages, in a user message.
                let mut text = super::tool_result_text(content);
                let images: Vec<serde_json::Value> = content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Image { data, mime_type } => Some(image_part(data, mime_type)),
                        _ => None,
                    })
                    .collect();
                if !images.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(tool_images_note(images.len()));
                    // Named, so the images of parallel calls can be told apart.
                    tool_images.push(serde_json::json!({
                        "type": "text",
                        "text": format!("From {tool_name} ({tool_call_id}):"),
                    }));
                    tool_images.extend(images);
                }
                let content_val = serde_json::json!(text);

                let mut msg_obj = serde_json::json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": content_val,
                });
                if compat.requires_tool_result_name {
                    msg_obj["name"] = serde_json::json!(tool_name);
                }
                messages.push(msg_obj);
            }
        }
    }
    push_tool_images(&mut messages, &mut tool_images, compat);
    maybe_insert_assistant_after_tool_results(&mut messages, compat);

    let max_tokens_val = config.max_tokens.unwrap_or(model_config.max_tokens);
    let mut body = serde_json::json!({
        "model": config.model,
        "stream": true,
        "stream_options": {"include_usage": true},
        "messages": messages,
    });

    match compat.max_tokens_field {
        MaxTokensField::MaxCompletionTokens => {
            body["max_completion_tokens"] = serde_json::json!(max_tokens_val);
        }
        MaxTokensField::MaxTokens => {
            body["max_tokens"] = serde_json::json!(max_tokens_val);
        }
    }

    if compat.supports_thinking_control {
        let thinking_type = if config.thinking_level == ThinkingLevel::Off {
            "disabled"
        } else {
            "enabled"
        };
        body["thinking"] = serde_json::json!({ "type": thinking_type });
    }

    if !config.tools.is_empty() {
        let tools: Vec<serde_json::Value> = config
            .tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();
        body["tools"] = serde_json::json!(tools);
    }

    // Prompt caching. OpenAI caches prefixes automatically once they exceed
    // ~1024 tokens, so there are no breakpoints to place — `prompt_cache_key`
    // only routes requests from one conversation toward the same cache. Gated
    // on the compat flag because the field is OpenAI's: a strict compat server
    // that validates unknown keys would reject the request outright, and the
    // providers that cache automatically were never reading it anyway.
    if compat.supports_prompt_cache_key {
        if let Some(key) = config.cache_session_key() {
            body["prompt_cache_key"] = serde_json::json!(key);
        }
    } else if config.cache_config.session_key.is_some() && config.cache_config.hints_enabled() {
        // A *derived* key going unsent is a missed optimization and stays
        // quiet. An *explicitly configured* one going unsent is a user
        // instruction being discarded — someone isolating tenants gets exactly
        // the sharing they were preventing. Matches the convention stated on
        // `StreamConfig::output_schema` and honoured by five providers.
        warn!(
            "CacheConfig::session_key is set, but provider '{}' does not accept \
             prompt_cache_key; the key is ignored and requests will not be routed \
             by session",
            model_config.provider
        );
    }

    // Structured outputs: native json_schema response format.
    if let Some(schema) = &config.output_schema {
        body["response_format"] = serde_json::json!({
            "type": "json_schema",
            "json_schema": {
                "name": schema.name,
                "schema": schema.schema,
                "strict": true,
            },
        });
    }

    // Nothing without `supports_reasoning_effort`; the DeepSeek-style ladder
    // with `supports_thinking_control` (its `Off` is `thinking: disabled`
    // above), else the model's declared ceiling. See `OpenAiCompat::chat_effort`.
    if let Some(effort) = compat.chat_reasoning_effort(&config.model, config.thinking_level) {
        body["reasoning_effort"] = serde_json::json!(effort);
    }

    if let Some(temp) = config.temperature {
        body["temperature"] = serde_json::json!(temp);
    }

    super::merge_extra_body(
        Some(model_config),
        &mut body,
        "Chat Completions",
        EXTRA_BODY_RESERVED,
    );

    body
}

/// An image as a Chat Completions content part.
fn image_part(data: &str, mime_type: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "image_url",
        "image_url": {"url": format!("data:{mime_type};base64,{data}")},
    })
}

/// What a tool message with images says in their place.
fn tool_images_note(images: usize) -> &'static str {
    if images == 1 {
        "[Its image is in the next user message.]"
    } else {
        "[Its images are in the next user message.]"
    }
}

/// Send the tool results' images, if any, as one user message after the
/// tool messages.
fn push_tool_images(
    messages: &mut Vec<serde_json::Value>,
    images: &mut Vec<serde_json::Value>,
    compat: &OpenAiCompat,
) {
    if images.is_empty() {
        return;
    }
    maybe_insert_assistant_after_tool_results(messages, compat);
    let content = std::mem::take(images);
    messages.push(serde_json::json!({"role": "user", "content": content}));
}

fn maybe_insert_assistant_after_tool_results(
    messages: &mut Vec<serde_json::Value>,
    compat: &OpenAiCompat,
) {
    if !compat.requires_assistant_after_tool_result {
        return;
    }

    let last_is_tool = messages
        .last()
        .and_then(|m| m.get("role"))
        .and_then(|role| role.as_str())
        == Some("tool");
    if last_is_tool {
        messages.push(serde_json::json!({
            "role": "assistant",
            "content": "",
        }));
    }
}

fn content_to_openai(content: &[Content]) -> serde_json::Value {
    if content.len() == 1 {
        if let Content::Text { text } = &content[0] {
            if !text.is_empty() {
                return serde_json::json!(text);
            }
        }
    }
    let parts: Vec<serde_json::Value> = content
        .iter()
        .filter(|c| !matches!(c, Content::Text { text } if text.is_empty()))
        .filter_map(|c| match c {
            Content::Text { text } => Some(serde_json::json!({"type": "text", "text": text})),
            Content::Image { data, mime_type } => Some(image_part(data, mime_type)),
            _ => None,
        })
        .collect();
    serde_json::json!(parts)
}

// OpenAI streaming response types
#[derive(Deserialize)]
struct OpenAiChunk {
    /// A mid-stream failure (OpenRouter and other gateways send
    /// `{"error":{…}}`, sometimes alongside `finish_reason: "error"`).
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

impl OpenAiDelta {
    /// This chunk's reasoning text, from the first field that carries any:
    /// `reasoning_content` (DeepSeek, Qwen), `reasoning` (xAI, OpenRouter),
    /// then `reasoning_details` (OpenRouter): the `text` of its
    /// `reasoning.text` entries and the `summary` of its `reasoning.summary`
    /// ones; other entries (encrypted data) carry nothing to show.
    /// One field per chunk, so a server that sends the text in two of them is
    /// not read twice (#497).
    fn reasoning_text(&self) -> Option<std::borrow::Cow<'_, str>> {
        use std::borrow::Cow;
        fn given(text: &Option<String>) -> Option<&str> {
            text.as_deref().filter(|t| !t.is_empty())
        }
        if let Some(text) = given(&self.reasoning_content).or_else(|| given(&self.reasoning)) {
            return Some(Cow::Borrowed(text));
        }
        let details: String = self
            .reasoning_details
            .as_ref()
            .and_then(|details| details.as_array())
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let key = match entry.get("type")?.as_str()? {
                    "reasoning.text" => "text",
                    "reasoning.summary" => "summary",
                    _ => return None,
                };
                entry.get(key)?.as_str()
            })
            .collect();
        (!details.is_empty()).then_some(Cow::Owned(details))
    }
}

#[derive(Deserialize)]
struct OpenAiChoice {
    delta: OpenAiDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct OpenAiDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    /// OpenRouter's structured form of the same text. Lenient: a value that
    /// is not an array, or an entry of any other shape, is ignored (a strict
    /// type here would fail the whole chunk and lose its text).
    #[serde(default)]
    reasoning_details: Option<serde_json::Value>,
    /// A model refusal, streamed in place of `content` (openai-python
    /// `ChoiceDelta.refusal`), followed by `finish_reason: "stop"`.
    #[serde(default)]
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OpenAiToolCallDelta>>,
}

#[derive(Deserialize)]
struct OpenAiToolCallDelta {
    #[serde(default)]
    index: u32,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<OpenAiFunctionDelta>,
}

#[derive(Deserialize)]
struct OpenAiFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// A token count that some servers send as explicit `null`.
///
/// `#[serde(default)]` covers only a *missing* key; `null` in a `u64` field
/// fails the whole payload — on Chat Completions the chunk carrying the usage
/// (often with the `finish_reason`), on Responses the terminal event.
///
/// Read as 0, which undercounts: the turn's cost comes out too low. So the
/// first `null` in the process is logged at `warn` (once, not per chunk — a
/// server that does this does it on every response).
pub(crate) fn null_as_zero<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    match Option::<u64>::deserialize(d)? {
        Some(n) => Ok(n),
        None => {
            warn_null_usage_count();
            Ok(0)
        }
    }
}

/// Whether [`null_as_zero`] has read a `null`, so tests can observe the
/// warning path without a process-global subscriber.
static NULL_USAGE_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn warn_null_usage_count() {
    if !NULL_USAGE_SEEN.swap(true, std::sync::atomic::Ordering::Relaxed) {
        warn!(
            "a usage token count arrived as null and was read as 0; token counts and cost \
             for such responses are undercounted. Logged once per process."
        );
    }
}

#[derive(Deserialize)]
struct OpenAiUsage {
    #[serde(default, deserialize_with = "null_as_zero")]
    prompt_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    completion_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    total_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<OpenAiPromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<OpenAiCompletionTokensDetails>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    prompt_cache_miss_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct OpenAiPromptTokensDetails {
    #[serde(default, deserialize_with = "null_as_zero")]
    cached_tokens: u64,
    /// Prompt tokens written to the cache on this request (openai-python
    /// `PromptTokensDetails.cache_write_tokens`). Billed at a premium on
    /// GPT-5.6 and later.
    #[serde(default, deserialize_with = "null_as_zero")]
    cache_write_tokens: u64,
}

#[derive(Deserialize)]
struct OpenAiCompletionTokensDetails {
    #[serde(default, deserialize_with = "null_as_zero")]
    reasoning_tokens: u64,
}

/// Maps a streamed usage chunk onto [`Usage`].
///
/// `prompt_tokens` includes both cached and cache-written tokens — OpenAI's
/// prompt-caching guide computes ordinary input as
/// `input_tokens - cached_tokens - cache_write_tokens`
/// (<https://developers.openai.com/api/docs/guides/prompt-caching>) — so `input`
/// excludes both, matching how the other providers split `Usage`. DeepSeek
/// reports the split directly as `prompt_cache_hit_tokens` /
/// `prompt_cache_miss_tokens`, which take precedence.
///
/// Reasoning tokens bill as output. OpenAI counts them inside
/// `completion_tokens` (`completion_tokens_details.reasoning_tokens` is a
/// breakdown); a provider may instead report them beside it, so that
/// `total_tokens = prompt_tokens + completion_tokens + reasoning_tokens`. They
/// are added to `output` only when `total_tokens` shows exactly that, so a
/// provider that includes them is never double-counted.
fn usage_from_openai(u: &OpenAiUsage) -> Usage {
    let details = u.prompt_tokens_details.as_ref();
    let cache_read = u
        .prompt_cache_hit_tokens
        .or_else(|| details.map(|d| d.cached_tokens))
        .unwrap_or(0);
    let cache_write = details.map(|d| d.cache_write_tokens).unwrap_or(0);
    Usage {
        input: u.prompt_cache_miss_tokens.unwrap_or_else(|| {
            u.prompt_tokens
                .saturating_sub(cache_read)
                .saturating_sub(cache_write)
        }),
        output: u.completion_tokens + reasoning_outside_completion(u),
        cache_read,
        cache_write,
        total_tokens: u.total_tokens,
    }
}

/// Reasoning tokens reported beside `completion_tokens` rather than inside it
/// (see [`usage_from_openai`]); 0 when they are inside, or not reported.
fn reasoning_outside_completion(u: &OpenAiUsage) -> u64 {
    let reasoning = u
        .completion_tokens_details
        .as_ref()
        .map_or(0, |d| d.reasoning_tokens);
    if reasoning > 0 && u.total_tokens == u.prompt_tokens + u.completion_tokens + reasoning {
        reasoning
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::model::{ModelConfig, ReasoningEffortCeiling};

    #[test]
    fn structured_output_sets_json_schema_response_format() {
        let mc = ModelConfig::openai("gpt-5.5", "GPT-5.5");
        let config = StreamConfig {
            model: "gpt-5.5".into(),
            system_prompt: "".into(),
            messages: vec![Message::user("Hello")],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(mc.clone()),
            cache_config: CacheConfig::default(),
            output_schema: Some(crate::provider::OutputSchema::new(
                "structured_output",
                serde_json::json!({"type": "object"}),
            )),
        };
        let body = build_request_body(&config, &mc, &OpenAiCompat::openai());
        assert_eq!(body["response_format"]["type"], "json_schema");
        assert_eq!(
            body["response_format"]["json_schema"]["name"],
            "structured_output"
        );
        assert_eq!(body["response_format"]["json_schema"]["strict"], true);
        assert_eq!(
            body["response_format"]["json_schema"]["schema"]["type"],
            "object"
        );
    }

    #[test]
    fn test_build_request_body_basic() {
        let model_config = ModelConfig::openai("gpt-4o", "GPT-4o");
        let config = StreamConfig {
            model: "gpt-4o".into(),
            system_prompt: "You are helpful.".into(),
            messages: vec![Message::user("Hello")],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &OpenAiCompat::openai());
        assert_eq!(body["model"], "gpt-4o");
        assert!(body["stream"].as_bool().unwrap());
        // Developer role for OpenAI
        assert_eq!(body["messages"][0]["role"], "developer");
        assert_eq!(body["messages"][1]["role"], "user");
        // max_completion_tokens for OpenAI
        assert!(body["max_completion_tokens"].is_number());
    }

    #[test]
    fn test_build_request_body_with_tools() {
        let model_config = ModelConfig::openai("gpt-4o", "GPT-4o");
        let compat = OpenAiCompat::openai();
        let config = StreamConfig {
            model: "gpt-4o".into(),
            system_prompt: String::new(),
            messages: vec![Message::user("List files")],
            tools: vec![ToolDefinition {
                name: "bash".into(),
                description: "Run a command".into(),
                parameters: serde_json::json!({"type": "object"}),
            }],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: Some(1024),
            temperature: Some(0.5),
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        assert!(body["tools"].is_array());
        assert_eq!(body["tools"][0]["function"]["name"], "bash");
        assert_eq!(body["temperature"], 0.5);
    }

    #[test]
    fn test_build_request_body_deepseek_off_uses_current_api_shape() {
        let model_config = ModelConfig::deepseek("deepseek-v4-flash", "DeepSeek V4 Flash");
        let compat = model_config.compat.as_ref().unwrap().clone();
        let config = StreamConfig {
            model: "deepseek-v4-flash".into(),
            system_prompt: "You are helpful.".into(),
            messages: vec![Message::user("Hello")],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: Some(1024),
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["max_tokens"], 1024);
        assert!(body.get("max_completion_tokens").is_none());
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body.get("reasoning_effort").is_none());
        // Anthropic's breakpoint markers never belong on this path.
        assert!(!body.to_string().contains("cache_control"));
        // Nor does OpenAI's routing key: DeepSeek caches automatically and
        // does not read it, so `supports_prompt_cache_key` stays off. Caching
        // is enabled here — this asserts the compat gate, not the master
        // switch.
        assert!(config.cache_config.enabled);
        assert!(!compat.supports_prompt_cache_key);
        assert!(body.get("prompt_cache_key").is_none());
    }

    fn assistant(text: &str) -> Message {
        Message::assistant(
            vec![Content::Text { text: text.into() }],
            StopReason::Stop,
            "gpt-5.5",
            "openai",
            Usage::default(),
        )
    }

    /// Build a body against native OpenAI, which is the only compat provider
    /// with `supports_prompt_cache_key` on.
    fn openai_body(cache_config: CacheConfig, messages: Vec<Message>) -> serde_json::Value {
        let model_config = ModelConfig::openai("gpt-5.5", "GPT-5.5");
        let compat = model_config.compat.as_ref().unwrap().clone();
        let mut config = StreamConfig::new("gpt-5.5", "test");
        config.system_prompt = "You are helpful.".into();
        config.messages = messages;
        config.model_config = Some(model_config.clone());
        config.cache_config = cache_config;
        build_request_body(&config, &model_config, &compat)
    }

    fn tool_call(id: &str) -> Content {
        Content::ToolCall {
            id: id.into(),
            name: "read_file".into(),
            arguments: serde_json::json!({}),
            provider_metadata: None,
        }
    }

    fn tool_result(id: &str, content: Vec<Content>) -> Message {
        Message::ToolResult {
            tool_call_id: id.into(),
            tool_name: "read_file".into(),
            content,
            is_error: false,
            timestamp: 0,
        }
    }

    fn image(data: &str) -> Content {
        Content::Image {
            data: data.into(),
            mime_type: "image/png".into(),
        }
    }

    fn roles(body: &serde_json::Value) -> Vec<String> {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap().to_owned())
            .collect()
    }

    /// Parallel calls: the tool messages stay together after their
    /// assistant message (the API requires it), and one user message after
    /// them carries every image, in order.
    #[test]
    fn images_of_several_tool_results_follow_the_tool_messages() {
        let calls = Message::assistant(
            vec![tool_call("a"), tool_call("b"), tool_call("c")],
            StopReason::ToolUse,
            "gpt-5.5",
            "openai",
            Usage::default(),
        );
        let body = openai_body(
            CacheConfig::default(),
            vec![
                Message::user("look"),
                calls,
                tool_result("a", vec![image("AAAA")]),
                tool_result(
                    "b",
                    vec![Content::Text {
                        text: "no image".into(),
                    }],
                ),
                tool_result(
                    "c",
                    vec![
                        Content::Text {
                            text: "a chart".into(),
                        },
                        image("CCCC"),
                        image("DDDD"),
                    ],
                ),
                assistant("red and blue"),
            ],
        );
        assert_eq!(
            roles(&body),
            [
                "developer",
                "user",
                "assistant",
                "tool",
                "tool",
                "tool",
                "user",
                "assistant"
            ]
        );
        let m = body["messages"].as_array().unwrap();
        assert_eq!(m[3]["content"], "[Its image is in the next user message.]");
        assert_eq!(m[4]["content"], "no image");
        assert_eq!(
            m[5]["content"],
            "a chart\n[Its images are in the next user message.]"
        );
        // Each tool's images under its name and call id.
        let parts: Vec<String> = m[6]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| match p["type"].as_str().unwrap() {
                "text" => p["text"].as_str().unwrap().to_owned(),
                _ => p["image_url"]["url"].as_str().unwrap().to_owned(),
            })
            .collect();
        assert_eq!(
            parts,
            [
                "From read_file (a):",
                "data:image/png;base64,AAAA",
                "From read_file (c):",
                "data:image/png;base64,CCCC",
                "data:image/png;base64,DDDD"
            ]
        );
    }

    /// Two tool turns with images: each turn's images follow its own tool
    /// messages; nothing is carried into the next turn.
    #[test]
    fn each_tool_turn_sends_its_own_images() {
        let call = |id: &str| {
            Message::assistant(
                vec![tool_call(id)],
                StopReason::ToolUse,
                "gpt-5.5",
                "openai",
                Usage::default(),
            )
        };
        let body = openai_body(
            CacheConfig::default(),
            vec![
                Message::user("look"),
                call("a"),
                tool_result("a", vec![image("AAAA")]),
                call("b"),
                tool_result("b", vec![image("BBBB")]),
                Message::user("and now?"),
            ],
        );
        assert_eq!(
            roles(&body),
            [
                "developer",
                "user",
                "assistant",
                "tool",
                "user",
                "assistant",
                "tool",
                "user",
                "user"
            ]
        );
        let m = body["messages"].as_array().unwrap();
        let url = |i: usize| m[i]["content"][1]["image_url"]["url"].clone();
        assert_eq!(url(4), "data:image/png;base64,AAAA");
        assert_eq!(url(7), "data:image/png;base64,BBBB");
        assert_eq!(m[7]["content"].as_array().unwrap().len(), 2);
        assert_eq!(m[8]["content"], "and now?");
    }

    /// A provider that wants an assistant message between tool results and
    /// a user message (`requires_assistant_after_tool_result`, Ollama's
    /// compat) gets one before the images too.
    #[test]
    fn tool_images_keep_the_assistant_after_tool_results_rule() {
        let model_config = ModelConfig::openai("gpt-5.5", "GPT-5.5");
        let compat = OpenAiCompat {
            requires_assistant_after_tool_result: true,
            ..OpenAiCompat::openai()
        };
        let mut config = StreamConfig::new("gpt-5.5", "test");
        config.messages = vec![
            Message::user("look"),
            Message::assistant(
                vec![tool_call("a")],
                StopReason::ToolUse,
                "m",
                "mistral",
                Usage::default(),
            ),
            tool_result("a", vec![image("AAAA")]),
        ];
        config.model_config = Some(model_config.clone());
        let body = build_request_body(&config, &model_config, &compat);
        assert_eq!(
            roles(&body),
            ["user", "assistant", "tool", "assistant", "user"]
        );
    }

    #[test]
    fn prompt_cache_key_is_sent_when_caching_is_enabled() {
        let body = openai_body(CacheConfig::default(), vec![Message::user("Hello")]);
        let key = body["prompt_cache_key"]
            .as_str()
            .expect("enabled caching must send a routing key");
        assert!(key.starts_with("yo-"), "unexpected key shape: {key}");
    }

    #[test]
    fn prompt_cache_key_is_absent_when_caching_is_off() {
        for cfg in [
            CacheConfig::disabled(),
            CacheConfig {
                strategy: CacheStrategy::Disabled,
                ..CacheConfig::default()
            },
        ] {
            let body = openai_body(cfg, vec![Message::user("Hello")]);
            assert!(
                body.get("prompt_cache_key").is_none(),
                "disabled caching must send no routing key"
            );
        }
    }

    #[test]
    fn explicit_session_key_wins_over_derivation() {
        let body = openai_body(
            CacheConfig::default().with_session_key("tenant-42/session-7"),
            vec![Message::user("Hello")],
        );
        assert_eq!(body["prompt_cache_key"], "tenant-42/session-7");
    }

    /// The point of keying on the *head* rather than the whole message list:
    /// a key that changed every turn would route each request to a fresh cache
    /// and defeat the feature it exists to serve.
    #[test]
    fn derived_key_is_stable_as_the_conversation_grows() {
        let turn_1 = openai_body(CacheConfig::default(), vec![Message::user("Hello")]);
        let turn_5 = openai_body(
            CacheConfig::default(),
            vec![
                Message::user("Hello"),
                assistant("Hi"),
                Message::user("Second"),
                assistant("Sure"),
                Message::user("Third"),
            ],
        );
        assert_eq!(turn_1["prompt_cache_key"], turn_5["prompt_cache_key"]);
    }

    #[test]
    fn key_survives_a_compaction_marker_replacing_the_head() {
        let normal = openai_body(
            CacheConfig::default(),
            vec![Message::user("Deploy the API")],
        );
        // What `compact_messages` leaves at index 0 once it drops the head.
        // Referencing the constant rather than copying its text, so changing
        // the marker cannot silently stop covering this scenario.
        let compacted = openai_body(
            CacheConfig::default(),
            vec![
                Message::user(crate::context::COMPACTION_MARKER),
                Message::user("Later turn"),
            ],
        );
        assert_eq!(normal["prompt_cache_key"], compacted["prompt_cache_key"]);
    }

    /// `prompt_cache_key` must reach **only** native OpenAI. The failure this
    /// guards is the one the gate exists for: a strict compat server rejects
    /// the entire request over an unknown field. Nothing else pins this — a
    /// future preset written as `..OpenAiCompat::openai()` (the pattern
    /// `gpt_5_5` already uses) would switch it on silently.
    #[test]
    fn prompt_cache_key_reaches_only_native_openai() {
        let must_not_send = [
            ModelConfig::deepseek("deepseek-v4-flash", "DeepSeek"),
            ModelConfig::groq("llama-3.3-70b", "Llama"),
            ModelConfig::xai("grok-4-1-fast", "Grok"),
            ModelConfig::mistral("mistral-large", "Mistral"),
            ModelConfig::zai("glm-4", "Z.ai"),
            ModelConfig::qwen("qwen-max", "Qwen"),
            ModelConfig::minimax("abab-6", "MiniMax"),
            ModelConfig::meta("llama-4", "Meta"),
        ];

        for model_config in must_not_send {
            let compat = model_config.compat.as_ref().cloned().unwrap_or_default();
            assert!(
                !compat.supports_prompt_cache_key,
                "{} must not advertise prompt_cache_key support",
                model_config.provider
            );

            let mut config = StreamConfig::new(model_config.id.clone(), "test");
            config.system_prompt = "You are helpful.".into();
            config.messages = vec![Message::user("Hello")];
            config.model_config = Some(model_config.clone());

            let body = build_request_body(&config, &model_config, &compat);
            assert!(
                body.get("prompt_cache_key").is_none(),
                "{} must not receive prompt_cache_key",
                model_config.provider
            );
        }

        // ...and the one that must.
        let openai = ModelConfig::openai("gpt-5.5", "GPT-5.5");
        assert!(openai.compat.as_ref().unwrap().supports_prompt_cache_key);
    }

    /// An explicit key set against a provider that cannot carry it is a user
    /// instruction being discarded; the request goes out without it and the
    /// call site warns rather than dropping it silently.
    #[test]
    fn ungated_provider_sends_no_key_even_when_set_explicitly() {
        let model_config = ModelConfig::deepseek("deepseek-v4-flash", "DeepSeek V4 Flash");
        let compat = model_config.compat.as_ref().unwrap().clone();
        let mut config = StreamConfig::new("deepseek-v4-flash", "test");
        config.system_prompt = "You are helpful.".into();
        config.messages = vec![Message::user("Hello")];
        config.model_config = Some(model_config.clone());
        config.cache_config = CacheConfig::default().with_session_key("tenant-42");

        let body = build_request_body(&config, &model_config, &compat);
        assert!(body.get("prompt_cache_key").is_none());
    }

    #[test]
    fn test_build_request_body_deepseek_thinking_enabled() {
        let model_config = ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro");
        let compat = model_config.compat.as_ref().unwrap().clone();
        let config = StreamConfig {
            model: "deepseek-v4-pro".into(),
            system_prompt: String::new(),
            messages: vec![Message::user("Solve this")],
            tools: vec![],
            thinking_level: ThinkingLevel::High,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["max_tokens"], 384_000);
    }

    fn thinking_config(
        model_config: &ModelConfig,
        level: ThinkingLevel,
    ) -> (StreamConfig, OpenAiCompat) {
        let config = StreamConfig {
            model: model_config.id.clone(),
            system_prompt: String::new(),
            messages: vec![Message::user("Solve this")],
            tools: vec![],
            thinking_level: level,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };
        (config, model_config.compat.as_ref().unwrap().clone())
    }

    fn effort_for(model_config: &ModelConfig, level: ThinkingLevel) -> serde_json::Value {
        let (config, compat) = thinking_config(model_config, level);
        build_request_body(&config, model_config, &compat)["reasoning_effort"].clone()
    }

    #[test]
    fn test_deepseek_max_reaches_the_max_rung_and_xhigh_does_not() {
        // DeepSeek's reasoning_effort ladder is low/high/max (api-docs.deepseek.com
        // /guides/thinking_mode). Only Max selects max; XHigh goes out as high,
        // which is what DeepSeek itself maps a requested xhigh to.
        let deepseek = ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro");
        assert_eq!(effort_for(&deepseek, ThinkingLevel::Max), "max");
        assert_eq!(effort_for(&deepseek, ThinkingLevel::XHigh), "high");
        let (config, compat) = thinking_config(&deepseek, ThinkingLevel::Max);
        let body = build_request_body(&config, &deepseek, &compat);
        assert_eq!(body["thinking"]["type"], "enabled");
    }

    #[test]
    fn test_deepseek_lower_levels_are_unchanged() {
        // Near-miss guard: only `Max` sends `max`. High stays `high`
        // (the old flag approach sent High as `max`); Medium goes out as
        // `medium`, which DeepSeek resolves server-side.
        let deepseek = ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro");
        assert_eq!(effort_for(&deepseek, ThinkingLevel::High), "high");
        assert_eq!(effort_for(&deepseek, ThinkingLevel::Medium), "medium");
        assert_eq!(effort_for(&deepseek, ThinkingLevel::Low), "low");
        assert_eq!(effort_for(&deepseek, ThinkingLevel::Minimal), "low");
    }

    const ALL_LEVELS: [ThinkingLevel; 7] = [
        ThinkingLevel::Off,
        ThinkingLevel::Minimal,
        ThinkingLevel::Low,
        ThinkingLevel::Medium,
        ThinkingLevel::High,
        ThinkingLevel::XHigh,
        ThinkingLevel::Max,
    ];

    fn with_effort_caps(
        mut model_config: ModelConfig,
        ceiling: ReasoningEffortCeiling,
    ) -> ModelConfig {
        let compat = model_config.compat.as_mut().unwrap();
        compat.max_reasoning_effort = ceiling;
        model_config
    }

    #[test]
    fn test_effort_ceiling_xhigh_sends_xhigh_for_xhigh_and_max() {
        // Positive control for the #176 fix: the clamp is lifted exactly as
        // far as the declared ceiling.
        let mc = with_effort_caps(
            ModelConfig::openai("gpt-5.4", "GPT-5.4"),
            ReasoningEffortCeiling::XHigh,
        );
        assert_eq!(effort_for(&mc, ThinkingLevel::XHigh), "xhigh");
        assert_eq!(effort_for(&mc, ThinkingLevel::Max), "xhigh");
        assert_eq!(effort_for(&mc, ThinkingLevel::High), "high");
        assert_eq!(effort_for(&mc, ThinkingLevel::Medium), "medium");
        assert_eq!(effort_for(&mc, ThinkingLevel::Minimal), "low");
    }

    #[test]
    fn test_effort_ceiling_max_sends_max_only_for_max() {
        let mc = with_effort_caps(
            ModelConfig::openai("gpt-5.6", "GPT-5.6"),
            ReasoningEffortCeiling::Max,
        );
        assert_eq!(effort_for(&mc, ThinkingLevel::Max), "max");
        assert_eq!(effort_for(&mc, ThinkingLevel::XHigh), "xhigh");
        assert_eq!(effort_for(&mc, ThinkingLevel::High), "high");
        assert_eq!(effort_for(&mc, ThinkingLevel::Low), "low");
    }

    #[test]
    fn test_off_omits_reasoning_effort_on_every_ceiling() {
        // `Off` sends nothing — the model runs at its own default — whatever
        // the ceiling, including the presets whose models have a `none` rung.
        for mc in [
            ModelConfig::gpt_5_5(),
            with_effort_caps(
                ModelConfig::openai("gpt-5.6", "GPT-5.6"),
                ReasoningEffortCeiling::Max,
            ),
            ModelConfig::openai("gpt-5", "GPT-5"),
            ModelConfig::xai("grok-4.7", "Grok 4.7"),
            ModelConfig::groq("llama", "Llama"),
        ] {
            let (config, compat) = thinking_config(&mc, ThinkingLevel::Off);
            let body = build_request_body(&config, &mc, &compat);
            assert!(body.get("reasoning_effort").is_none(), "{}", mc.id);
            // Positive control: the same config does send an effort when
            // thinking is on, so the omission above is Off's doing.
            if compat.supports_reasoning_effort {
                assert_eq!(effort_for(&mc, ThinkingLevel::Low), "low", "{}", mc.id);
            }
        }
    }

    #[test]
    fn test_gpt_5_5_preset_reaches_xhigh_and_omits_effort_for_off() {
        // gpt-5.5: low/medium/high/xhigh, no max.
        let gpt = ModelConfig::gpt_5_5();
        assert!(effort_for(&gpt, ThinkingLevel::Off).is_null());
        assert_eq!(effort_for(&gpt, ThinkingLevel::XHigh), "xhigh");
        assert_eq!(effort_for(&gpt, ThinkingLevel::Max), "xhigh");
        assert_eq!(effort_for(&gpt, ThinkingLevel::High), "high");
        assert_eq!(effort_for(&gpt, ThinkingLevel::Medium), "medium");
        assert_eq!(effort_for(&gpt, ThinkingLevel::Low), "low");
    }

    #[test]
    fn test_deepseek_ignores_the_openai_effort_caps() {
        // DeepSeek's ladder is its own: even with an OpenAI ceiling
        // declared on it, Off stays `thinking: disabled` with no effort,
        // XHigh stays `high` and Max stays `max`.
        for ceiling in [
            ReasoningEffortCeiling::High,
            ReasoningEffortCeiling::XHigh,
            ReasoningEffortCeiling::Max,
        ] {
            let deepseek = with_effort_caps(
                ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro"),
                ceiling,
            );
            assert_eq!(effort_for(&deepseek, ThinkingLevel::XHigh), "high");
            assert_eq!(effort_for(&deepseek, ThinkingLevel::Max), "max");
            let (config, compat) = thinking_config(&deepseek, ThinkingLevel::Off);
            let body = build_request_body(&config, &deepseek, &compat);
            assert!(body.get("reasoning_effort").is_none());
            assert_eq!(body["thinking"]["type"], "disabled");
        }
    }

    /// Thinking control without effort support: `thinking` is written and
    /// `reasoning_effort` never is — a provider that did not declare the
    /// field would reject it. Whatever the ceiling.
    #[test]
    fn thinking_control_without_effort_support_sends_no_effort() {
        for ceiling in [
            ReasoningEffortCeiling::High,
            ReasoningEffortCeiling::XHigh,
            ReasoningEffortCeiling::Max,
        ] {
            let compat = OpenAiCompat {
                supports_thinking_control: true,
                max_reasoning_effort: ceiling,
                ..OpenAiCompat::default()
            };
            assert!(!compat.supports_reasoning_effort);
            let mc = ModelConfig::openai_compat("http://h/v1", "m", "p", compat);
            for level in ALL_LEVELS {
                let (config, compat) = thinking_config(&mc, level);
                let body = build_request_body(&config, &mc, &compat);
                assert!(body.get("reasoning_effort").is_none(), "{level:?}");
                let thinking = if level == ThinkingLevel::Off {
                    "disabled"
                } else {
                    "enabled"
                };
                assert_eq!(body["thinking"]["type"], thinking, "{level:?}");
                assert_eq!(compat.chat_effort(level), None, "{level:?}");
            }
        }
    }

    /// The mapping every provider used before `max_reasoning_effort`
    /// existed, transcribed from the removed code.
    fn legacy_effort(level: ThinkingLevel, compat: &OpenAiCompat) -> Option<&'static str> {
        if level == ThinkingLevel::Off || !compat.supports_reasoning_effort {
            return None;
        }
        Some(match level {
            ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::Max if compat.supports_thinking_control => "max",
            _ => "high",
        })
    }

    /// #496: the OpenRouter preset sends every level, up to `max` (`Minimal`
    /// as `low`, like every preset); `Off` sends nothing. Through
    /// `ModelConfig::preset` too — a routed DeepSeek id uses OpenRouter's
    /// ladder, not DeepSeek's own.
    #[test]
    fn the_openrouter_preset_sends_the_effort_up_to_max() {
        let by_hand = ModelConfig::openai_compat(
            "https://openrouter.ai/api/v1",
            "some/model",
            "openrouter",
            OpenAiCompat::openrouter(),
        );
        let preset = ModelConfig::preset("openrouter", "deepseek/deepseek-v4.1-flash")
            .expect("a routed model with bundled limits");
        for mc in [by_hand, preset] {
            assert_openrouter_ladder(&mc);
        }
    }

    fn assert_openrouter_ladder(mc: &ModelConfig) {
        let mc = mc.clone();
        for (level, sent) in [
            (ThinkingLevel::Off, None),
            (ThinkingLevel::Minimal, Some("low")),
            (ThinkingLevel::Low, Some("low")),
            (ThinkingLevel::Medium, Some("medium")),
            (ThinkingLevel::High, Some("high")),
            (ThinkingLevel::XHigh, Some("xhigh")),
            (ThinkingLevel::Max, Some("max")),
        ] {
            let (config, compat) = thinking_config(&mc, level);
            let body = build_request_body(&config, &mc, &compat);
            assert_eq!(
                body.get("reasoning_effort").and_then(|e| e.as_str()),
                sent,
                "{} at {level:?}",
                mc.id
            );
            assert!(body.get("thinking").is_none(), "{} at {level:?}", mc.id);
        }
    }

    /// #502: `OpenAiCompat::chat_effort` is what the request carries, for
    /// every preset listed here, both ladders and every ceiling — so a host asking it
    /// before sending gets the wire value, `None` meaning no field. This
    /// pins the builder to the method; the ladders' values are pinned by
    /// the tests around it and by `effort_ladders_by_value` in `model.rs`.
    #[test]
    fn chat_effort_is_what_the_request_carries() {
        let mut compats = vec![
            OpenAiCompat::default(),
            OpenAiCompat::openai(),
            OpenAiCompat::xai(),
            OpenAiCompat::groq(),
            OpenAiCompat::cerebras(),
            OpenAiCompat::openrouter(),
            OpenAiCompat::mistral(),
            OpenAiCompat::deepseek(),
            OpenAiCompat::minimax(),
            OpenAiCompat::meta(),
            OpenAiCompat::zai(),
            OpenAiCompat::qwen(),
            OpenAiCompat::ollama(),
        ];
        // Every ceiling on the plain ladder, and on the DeepSeek-style one
        // (which ignores it).
        for ceiling in [
            ReasoningEffortCeiling::High,
            ReasoningEffortCeiling::XHigh,
            ReasoningEffortCeiling::Max,
        ] {
            for base in [OpenAiCompat::openai(), OpenAiCompat::deepseek()] {
                let mut compat = base;
                compat.max_reasoning_effort = ceiling;
                compats.push(compat);
            }
        }
        let mut sent_some = 0;
        for (n, compat) in compats.into_iter().enumerate() {
            let mc = ModelConfig::openai_compat("http://h/v1", format!("m{n}"), "p", compat);
            for level in ALL_LEVELS {
                let (config, compat) = thinking_config(&mc, level);
                let body = build_request_body(&config, &mc, &compat);
                let sent = body.get("reasoning_effort").and_then(|e| e.as_str());
                assert_eq!(sent, compat.chat_effort(level), "compat {n} at {level:?}");
                sent_some += usize::from(sent.is_some());
            }
        }
        assert!(
            sent_some > 50,
            "the comparison is not of `None` with `None`"
        );

        // The two ladders differ where it matters.
        let deepseek = OpenAiCompat::deepseek();
        assert_eq!(deepseek.chat_effort(ThinkingLevel::XHigh), Some("high"));
        assert_eq!(deepseek.chat_effort(ThinkingLevel::Max), Some("max"));
        assert_eq!(deepseek.chat_effort(ThinkingLevel::Off), None);
        let openai = OpenAiCompat::openai();
        assert_eq!(openai.chat_effort(ThinkingLevel::Max), Some("high"));
        // No `supports_reasoning_effort`: Chat Completions sends nothing,
        // while the Responses API always carries an effort.
        let groq = OpenAiCompat::groq();
        assert_eq!(groq.chat_effort(ThinkingLevel::High), None);
        assert_eq!(groq.responses_effort(ThinkingLevel::High), Some("high"));
    }

    #[test]
    fn test_presets_without_effort_caps_send_byte_identical_bodies() {
        // Near-miss guard for #176: the capability is opt-in. Every preset
        // that did not gain a ceiling must produce exactly
        // the body it produced before — compared as whole bodies against a
        // copy with the legacy effort spliced in, so a stray field or a
        // moved key fails too.
        let unchanged = [
            ModelConfig::openai("gpt-5.5", "GPT-5.5"),
            ModelConfig::openai("o3", "o3"),
            ModelConfig::meta("muse-spark-1.2", "Muse Spark 1.2"),
            ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro"),
            ModelConfig::groq("llama-3.3-70b-versatile", "Llama"),
            ModelConfig::qwen("qwen3.6-plus", "Qwen"),
            ModelConfig::zai("glm-5", "GLM-5"),
            ModelConfig::minimax("MiniMax-M1", "M1"),
            ModelConfig::mistral("mistral-large-latest", "Mistral"),
            ModelConfig::ollama("http://localhost:11434/v1", "m"),
            ModelConfig::local("http://localhost:1234/v1", "m"),
            ModelConfig::openai_compat("http://h/v1", "m", "p", OpenAiCompat::cerebras()),
        ];
        for mc in &unchanged {
            let compat = mc.compat.as_ref().unwrap();
            assert_eq!(compat.max_reasoning_effort, ReasoningEffortCeiling::High);
            for level in ALL_LEVELS {
                let (config, compat) = thinking_config(mc, level);
                let body = build_request_body(&config, mc, &compat);
                let mut expected = body.clone();
                expected.as_object_mut().unwrap().remove("reasoning_effort");
                if let Some(e) = legacy_effort(level, &compat) {
                    expected["reasoning_effort"] = serde_json::json!(e);
                }
                assert_eq!(
                    serde_json::to_string(&body).unwrap(),
                    serde_json::to_string(&expected).unwrap(),
                    "{} at {level:?}",
                    mc.id
                );
            }
        }
    }

    #[test]
    fn test_off_bodies_are_byte_identical_to_pre_176_for_capped_presets() {
        // The presets that did gain a ceiling: at `Off` their body is exactly
        // the pre-#176 one — the body the same config builds when it takes no
        // effort at all, so no `reasoning_effort` key and nothing else moved.
        for mc in [
            ModelConfig::gpt_5_5(),
            ModelConfig::xai("grok-4.7", "Grok 4.7"),
            with_effort_caps(
                ModelConfig::openai("gpt-6-sol", "GPT-6 Sol"),
                ReasoningEffortCeiling::Max,
            ),
        ] {
            let (config, compat) = thinking_config(&mc, ThinkingLevel::Off);
            let body = build_request_body(&config, &mc, &compat);
            let mut legacy_compat = compat.clone();
            legacy_compat.supports_reasoning_effort = false;
            let mut legacy_mc = mc.clone();
            legacy_mc.compat = Some(legacy_compat.clone());
            let legacy = build_request_body(&config, &legacy_mc, &legacy_compat);
            assert!(legacy_effort(ThinkingLevel::Off, &compat).is_none());
            assert_eq!(
                serde_json::to_string(&body).unwrap(),
                serde_json::to_string(&legacy).unwrap(),
                "{}",
                mc.id
            );
        }
    }

    #[test]
    fn test_effort_caps_deserialize_to_legacy_defaults() {
        // A compat persisted before the fields existed keeps its old behaviour.
        let mut v = serde_json::to_value(OpenAiCompat::openai()).unwrap();
        let obj = v.as_object_mut().unwrap();
        assert_eq!(obj.remove("max_reasoning_effort").unwrap(), "high");
        assert!(obj.get("supports_effort_none").is_none());
        let back: OpenAiCompat = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(back.max_reasoning_effort, ReasoningEffortCeiling::High);
        // A compat persisted by a pre-release build that still carried
        // `supports_effort_none` loads; the key is ignored.
        v["supports_effort_none"] = serde_json::json!(true);
        let back: OpenAiCompat = serde_json::from_value(v).unwrap();
        assert_eq!(back.max_reasoning_effort, ReasoningEffortCeiling::High);
        // The wire names of the rungs.
        for (ceiling, name) in [
            (ReasoningEffortCeiling::High, "high"),
            (ReasoningEffortCeiling::XHigh, "xhigh"),
            (ReasoningEffortCeiling::Max, "max"),
        ] {
            assert_eq!(serde_json::to_value(ceiling).unwrap(), name);
        }
    }

    #[test]
    fn test_openai_xhigh_and_max_clamp_to_high() {
        // A provider without DeepSeek-style thinking control tops out at
        // `high` and rejects unknown strings, so the upper rungs clamp.
        let openai = ModelConfig::openai("gpt-5.5", "GPT-5.5");
        assert_eq!(effort_for(&openai, ThinkingLevel::XHigh), "high");
        assert_eq!(effort_for(&openai, ThinkingLevel::Max), "high");
        assert_eq!(effort_for(&openai, ThinkingLevel::High), "high");
        assert_eq!(effort_for(&openai, ThinkingLevel::Medium), "medium");
        assert_eq!(effort_for(&openai, ThinkingLevel::Low), "low");
    }

    #[test]
    fn test_build_request_body_qwen_uses_max_tokens_and_streaming_usage() {
        let model_config = ModelConfig::qwen("qwen3.6-plus", "Qwen 3.6 Plus");
        let compat = model_config.compat.as_ref().unwrap().clone();
        let config = StreamConfig {
            model: "qwen3.6-plus".into(),
            system_prompt: "You are helpful.".into(),
            messages: vec![Message::user("Hello")],
            tools: vec![],
            thinking_level: ThinkingLevel::High,
            api_key: "test".into(),
            max_tokens: Some(2048),
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["max_tokens"], 2048);
        assert!(body.get("max_completion_tokens").is_none());
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn test_build_request_body_qwen_tools_use_openai_shape() {
        let model_config = ModelConfig::qwen("qwen3-coder-plus", "Qwen 3 Coder Plus");
        let compat = model_config.compat.as_ref().unwrap().clone();
        let config = StreamConfig {
            model: "qwen3-coder-plus".into(),
            system_prompt: String::new(),
            messages: vec![Message::user("List files")],
            tools: vec![ToolDefinition {
                name: "list_files".into(),
                description: "List files".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"}
                    }
                }),
            }],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "list_files");
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["properties"]["path"]["type"],
            "string"
        );
    }

    #[test]
    fn test_deepseek_usage_cache_fields_parse() {
        let chunk: OpenAiChunk = serde_json::from_value(serde_json::json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 100,
                "prompt_cache_hit_tokens": 70,
                "prompt_cache_miss_tokens": 30,
                "completion_tokens": 10,
                "total_tokens": 110
            }
        }))
        .unwrap();

        let usage = usage_from_openai(&chunk.usage.unwrap());
        assert_eq!(usage.input, 30);
        assert_eq!(usage.cache_read, 70);
        assert_eq!(usage.cache_write, 0);
        assert_eq!(usage.output, 10);
        assert_eq!(usage.total_tokens, 110);
    }

    /// Reasoning tokens reported beside `completion_tokens` (total =
    /// prompt + completion + reasoning) are output; reported inside it (total =
    /// prompt + completion, OpenAI's convention) they are not added again.
    #[test]
    fn test_reasoning_tokens_count_once() {
        let usage = |json: serde_json::Value| {
            let chunk: OpenAiChunk =
                serde_json::from_value(serde_json::json!({ "choices": [], "usage": json }))
                    .unwrap();
            usage_from_openai(&chunk.usage.unwrap())
        };
        let beside = usage(serde_json::json!({
            "prompt_tokens": 32,
            "completion_tokens": 9,
            "completion_tokens_details": { "reasoning_tokens": 94 },
            "total_tokens": 135
        }));
        assert_eq!(beside.output, 103, "visible + reasoning");
        let inside = usage(serde_json::json!({
            "prompt_tokens": 32,
            "completion_tokens": 103,
            "completion_tokens_details": { "reasoning_tokens": 94 },
            "total_tokens": 135
        }));
        assert_eq!(inside.output, 103, "already counted");
    }

    #[test]
    fn test_usage_tolerates_explicit_nulls() {
        // One `null` count used to fail the whole chunk, dropping the usage
        // and any finish_reason riding on it.
        let chunk: OpenAiChunk = serde_json::from_str(
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":100,"completion_tokens":null,"total_tokens":null,
                         "prompt_tokens_details":{"cached_tokens":null,"cache_write_tokens":null}}}"#,
        )
        .unwrap();
        assert_eq!(chunk.choices[0].finish_reason.as_deref(), Some("stop"));
        let usage = usage_from_openai(chunk.usage.as_ref().unwrap());
        assert_eq!((usage.input, usage.output, usage.cache_read), (100, 0, 0));
        // ...but not silently: the null took the warning path.
        assert!(NULL_USAGE_SEEN.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn null_as_zero_reads_numbers_unchanged() {
        #[derive(Deserialize)]
        struct N {
            #[serde(deserialize_with = "null_as_zero")]
            n: u64,
        }
        let n: N = serde_json::from_str(r#"{"n":7}"#).unwrap();
        assert_eq!(n.n, 7);
        let n: N = serde_json::from_str(r#"{"n":null}"#).unwrap();
        assert_eq!(n.n, 0);
        assert!(NULL_USAGE_SEEN.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn test_usage_cache_write_tokens_parsed_and_excluded_from_input() {
        // prompt_tokens includes both the cached and the cache-written tokens
        // (OpenAI's prompt-caching guide: ordinary input =
        // input_tokens - cached_tokens - cache_write_tokens).
        let chunk: OpenAiChunk = serde_json::from_value(serde_json::json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 15000,
                "completion_tokens": 200,
                "total_tokens": 15200,
                "prompt_tokens_details": {
                    "cached_tokens": 12000,
                    "cache_write_tokens": 2500
                }
            }
        }))
        .unwrap();
        let usage = usage_from_openai(&chunk.usage.unwrap());
        assert_eq!(usage.cache_read, 12000);
        assert_eq!(usage.cache_write, 2500);
        assert_eq!(usage.input, 500);
        assert_eq!(usage.output, 200);
        assert_eq!(usage.total_tokens, 15200);
    }

    #[test]
    fn test_usage_without_cache_write_tokens_is_unchanged() {
        // Positive control: a chunk with only cached_tokens splits as before.
        let chunk: OpenAiChunk = serde_json::from_value(serde_json::json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 5,
                "total_tokens": 1005,
                "prompt_tokens_details": {"cached_tokens": 768}
            }
        }))
        .unwrap();
        let usage = usage_from_openai(&chunk.usage.unwrap());
        assert_eq!(usage.input, 232);
        assert_eq!(usage.cache_read, 768);
        assert_eq!(usage.cache_write, 0);
    }

    #[test]
    fn test_content_to_openai_simple_text() {
        let content = vec![Content::Text {
            text: "hello".into(),
        }];
        let result = content_to_openai(&content);
        assert_eq!(result, "hello");
    }

    #[test]
    fn test_content_to_openai_filters_empty_text() {
        let content = vec![
            Content::Text { text: "".into() },
            Content::Text {
                text: "hello".into(),
            },
            Content::Text { text: "".into() },
        ];
        let result = content_to_openai(&content);
        let parts = result.as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], "hello");
    }

    #[test]
    fn test_content_to_openai_single_empty_text_filtered() {
        let content = vec![Content::Text { text: "".into() }];
        let result = content_to_openai(&content);
        let parts = result.as_array().unwrap();
        assert!(parts.is_empty());
    }

    #[test]
    fn test_content_to_openai_multipart() {
        let content = vec![
            Content::Text {
                text: "look at this".into(),
            },
            Content::Image {
                data: "abc".into(),
                mime_type: "image/png".into(),
            },
        ];
        let result = content_to_openai(&content);
        assert!(result.is_array());
        assert_eq!(result[0]["type"], "text");
        assert_eq!(result[1]["type"], "image_url");
    }

    #[test]
    fn test_tool_result_with_image() {
        let model_config = ModelConfig::openai("gpt-4o", "GPT-4o");
        let compat = OpenAiCompat::openai();
        let config = StreamConfig {
            model: "gpt-4o".into(),
            system_prompt: String::new(),
            messages: vec![
                Message::Assistant {
                    content: vec![Content::ToolCall {
                        provider_metadata: None,
                        id: "call-1".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "img.png"}),
                    }],
                    stop_reason: StopReason::ToolUse,
                    model: "test".into(),
                    provider: "test".into(),
                    usage: Usage::default(),
                    timestamp: 0,
                    error_message: None,
                },
                Message::ToolResult {
                    tool_call_id: "call-1".into(),
                    tool_name: "read_file".into(),
                    content: vec![Content::Image {
                        data: "aW1hZ2VkYXRh".into(),
                        mime_type: "image/png".into(),
                    }],
                    is_error: false,
                    timestamp: 0,
                },
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        let msgs = body["messages"].as_array().unwrap();
        // A `tool` message may carry only text (OpenAI: "Image URLs are only
        // allowed for messages with role 'user'"): it says where the image
        // went, and a user message after it carries the image.
        let tool_msg = &msgs[msgs.len() - 2];
        assert_eq!(tool_msg["role"], "tool");
        assert_eq!(tool_msg["content"], tool_images_note(1));
        let user = msgs.last().unwrap();
        assert_eq!(user["role"], "user");
        let content = user["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image_url");
        assert!(content[1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
    }

    #[test]
    fn test_tool_result_text_only_uses_string() {
        let model_config = ModelConfig::openai("gpt-4o", "GPT-4o");
        let compat = OpenAiCompat::openai();
        let config = StreamConfig {
            model: "gpt-4o".into(),
            system_prompt: String::new(),
            messages: vec![Message::ToolResult {
                tool_call_id: "call-1".into(),
                tool_name: "bash".into(),
                content: vec![Content::Text {
                    text: "hello".into(),
                }],
                is_error: false,
                timestamp: 0,
            }],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        let msgs = body["messages"].as_array().unwrap();
        let tool_msg = msgs.last().unwrap();
        // Text-only: content should be a plain string
        assert_eq!(tool_msg["content"], "hello");
    }

    #[test]
    fn test_tool_result_sends_every_text_block() {
        // An MCP server may answer in several text blocks (ESLint's: an intro,
        // the findings, a closing note); the model must see all of them.
        let model_config = ModelConfig::openai("gpt-4o", "GPT-4o");
        let compat = OpenAiCompat::openai();
        let config = StreamConfig {
            model: "gpt-4o".into(),
            system_prompt: String::new(),
            messages: vec![Message::ToolResult {
                tool_call_id: "call-1".into(),
                tool_name: "lint".into(),
                content: vec![
                    Content::Text {
                        text: "Here are the results:".into(),
                    },
                    Content::Text {
                        text: "[{\"line\":3}]".into(),
                    },
                ],
                is_error: false,
                timestamp: 0,
            }],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        let tool_msg = body["messages"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(tool_msg["content"], "Here are the results:\n[{\"line\":3}]");
    }
    #[test]
    fn test_ollama_inserts_assistant_after_tool_result_run() {
        let model_config = ModelConfig::ollama("http://localhost:11434/v1", "llama3.1:8b");
        let compat = model_config.compat.as_ref().unwrap().clone();
        let config = StreamConfig {
            model: "llama3.1:8b".into(),
            system_prompt: String::new(),
            messages: vec![
                Message::Assistant {
                    content: vec![Content::ToolCall {
                        provider_metadata: None,
                        id: "call-1".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"cmd": "ls"}),
                    }],
                    stop_reason: StopReason::ToolUse,
                    model: "test".into(),
                    provider: "test".into(),
                    usage: Usage::default(),
                    timestamp: 0,
                    error_message: None,
                },
                Message::ToolResult {
                    tool_call_id: "call-1".into(),
                    tool_name: "bash".into(),
                    content: vec![Content::Text {
                        text: "a.txt\nb.txt".into(),
                    }],
                    is_error: false,
                    timestamp: 0,
                },
                Message::User {
                    content: vec![Content::Text {
                        text: "which is largest?".into(),
                    }],
                    timestamp: 0,
                },
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "assistant");
        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "");
        assert_eq!(msgs[3]["role"], "user");
    }

    #[test]
    fn test_ollama_inserts_one_assistant_after_multiple_tool_results() {
        let model_config = ModelConfig::ollama("http://localhost:11434/v1", "qwen2.5-coder:7b");
        let compat = model_config.compat.as_ref().unwrap().clone();
        let config = StreamConfig {
            model: "qwen2.5-coder:7b".into(),
            system_prompt: String::new(),
            messages: vec![
                Message::ToolResult {
                    tool_call_id: "call-1".into(),
                    tool_name: "read_file".into(),
                    content: vec![Content::Text { text: "a".into() }],
                    is_error: false,
                    timestamp: 0,
                },
                Message::ToolResult {
                    tool_call_id: "call-2".into(),
                    tool_name: "read_file".into(),
                    content: vec![Content::Text { text: "b".into() }],
                    is_error: false,
                    timestamp: 0,
                },
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "tool");
        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["content"], "");
    }

    #[test]
    fn test_ollama_does_not_insert_assistant_before_existing_assistant() {
        let model_config = ModelConfig::ollama("http://localhost:11434/v1", "llama3.1:8b");
        let compat = model_config.compat.as_ref().unwrap().clone();
        let config = StreamConfig {
            model: "llama3.1:8b".into(),
            system_prompt: String::new(),
            messages: vec![
                Message::ToolResult {
                    tool_call_id: "call-1".into(),
                    tool_name: "read_file".into(),
                    content: vec![Content::Text { text: "a".into() }],
                    is_error: false,
                    timestamp: 0,
                },
                Message::Assistant {
                    content: vec![Content::Text {
                        text: "The file contains a.".into(),
                    }],
                    stop_reason: StopReason::Stop,
                    model: "test".into(),
                    provider: "test".into(),
                    usage: Usage::default(),
                    timestamp: 0,
                    error_message: None,
                },
                Message::User {
                    content: vec![Content::Text {
                        text: "thanks".into(),
                    }],
                    timestamp: 0,
                },
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, &model_config, &compat);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "tool");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"][0]["text"], "The file contains a.");
        assert_eq!(msgs[2]["role"], "user");
    }

    fn thinking_tool_history() -> Vec<Message> {
        vec![
            Message::user("What's the weather in Hangzhou?"),
            Message::assistant(
                vec![
                    Content::thinking("Need the date first."),
                    Content::tool_call("call-1", "get_date", serde_json::json!({})),
                ],
                StopReason::ToolUse,
                "deepseek-v4-pro",
                "deepseek",
                Usage::default(),
            ),
            Message::ToolResult {
                tool_call_id: "call-1".into(),
                tool_name: "get_date".into(),
                content: vec![Content::Text {
                    text: "2026-09-25".into(),
                }],
                is_error: false,
                timestamp: 0,
            },
            Message::assistant(
                vec![
                    Content::thinking("Have the date. "),
                    Content::thinking("Answer now."),
                    Content::Text {
                        text: "Cloudy, 7-13C.".into(),
                    },
                ],
                StopReason::Stop,
                "deepseek-v4-pro",
                "deepseek",
                Usage::default(),
            ),
            Message::user("And tomorrow?"),
        ]
    }

    fn history_body(
        model_config: &ModelConfig,
        messages: Vec<Message>,
        with_tools: bool,
    ) -> serde_json::Value {
        let compat = model_config.compat.as_ref().unwrap().clone();
        let config = StreamConfig {
            model: model_config.id.clone(),
            system_prompt: String::new(),
            messages,
            tools: if with_tools {
                vec![ToolDefinition {
                    name: "get_date".into(),
                    description: "Get the current date".into(),
                    parameters: serde_json::json!({"type": "object"}),
                }]
            } else {
                vec![]
            },
            thinking_level: ThinkingLevel::High,
            api_key: "test".into(),
            max_tokens: None,
            temperature: None,
            model_config: Some(model_config.clone()),
            cache_config: CacheConfig::default(),
            output_schema: None,
        };
        build_request_body(&config, model_config, &compat)
    }

    #[test]
    fn test_deepseek_replays_reasoning_content_with_tools() {
        // api-docs.deepseek.com/guides/thinking_mode: with tools, the
        // reasoning_content of all previous turns must be passed back, even
        // turns without a tool call, or the API returns 400.
        let deepseek = ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro");
        let body = history_body(&deepseek, thinking_tool_history(), true);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["reasoning_content"], "Need the date first.");
        assert_eq!(msgs[1]["tool_calls"][0]["function"]["name"], "get_date");
        // The turn without a tool call carries its reasoning too, joined.
        assert_eq!(msgs[3]["role"], "assistant");
        assert_eq!(msgs[3]["reasoning_content"], "Have the date. Answer now.");
        assert_eq!(msgs[3]["content"][0]["text"], "Cloudy, 7-13C.");
        // Never on user or tool messages.
        assert!(msgs[0].get("reasoning_content").is_none());
        assert!(msgs[2].get("reasoning_content").is_none());
        assert!(msgs[4].get("reasoning_content").is_none());
    }

    /// Encrypted reasoning from another API has no text: a turn holding only
    /// that sends no `reasoning_content` (never an empty one), and its
    /// opaque data never leaves.
    #[test]
    fn test_redacted_thinking_is_not_replayed_as_reasoning_content() {
        use crate::provider::ApiProtocol;
        let deepseek = ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro");
        let history = vec![
            Message::user("hi"),
            Message::assistant(
                vec![
                    Content::thinking_redacted(ApiProtocol::AnthropicMessages, "OPAQUE"),
                    Content::Text { text: "ok".into() },
                ],
                StopReason::Stop,
                "claude-opus-5-5",
                "anthropic",
                Usage::default(),
            ),
            Message::user("next"),
        ];
        let body = history_body(&deepseek, history, true);
        assert!(body["messages"][1].get("reasoning_content").is_none());
        assert!(!body.to_string().contains("OPAQUE"), "{body}");
    }

    #[test]
    fn test_deepseek_omits_reasoning_content_without_tools() {
        // Without tools DeepSeek ignores reasoning_content, so it is not sent.
        let deepseek = ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro");
        let body = history_body(&deepseek, thinking_tool_history(), false);
        assert!(!body.to_string().contains("reasoning_content"));
    }

    #[test]
    fn test_other_providers_never_send_reasoning_content() {
        // Near-miss: the same history with tools, on providers without the
        // flag. The body must be byte-identical to the one built from a
        // history with the thinking blocks removed, i.e. what was sent before.
        let mut stripped = thinking_tool_history();
        for m in &mut stripped {
            if let Message::Assistant { content, .. } = m {
                content.retain(|c| !matches!(c, Content::Thinking { .. }));
            }
        }
        for mc in [
            ModelConfig::openai("gpt-5.5", "GPT-5.5"),
            ModelConfig::xai("grok-4.7", "Grok 4.7"),
            ModelConfig::qwen("qwen3.6-plus", "Qwen 3.6 Plus"),
            ModelConfig::groq("llama-3.3-70b-versatile", "Llama 3.3 70B"),
        ] {
            let body = history_body(&mc, thinking_tool_history(), true);
            assert!(
                !body.to_string().contains("reasoning_content"),
                "{} sent reasoning_content",
                mc.provider
            );
            let baseline = history_body(&mc, stripped.clone(), true);
            assert_eq!(body.to_string(), baseline.to_string(), "{}", mc.provider);
        }
    }

    /// Streamed `reasoning_details` fragments join into the entries a
    /// non-streamed response would have carried, in the order received.
    #[test]
    fn reasoning_details_fragments_join_in_order() {
        let mut kept = Vec::new();
        for chunk in [
            serde_json::json!([{"type": "reasoning.summary", "summary": "Plan: ", "index": 0}]),
            serde_json::json!([{"type": "reasoning.summary", "summary": "look it up.", "index": 0}]),
            // A new index is a new entry, even of the same type.
            serde_json::json!([{"type": "reasoning.summary", "summary": "Then answer.", "index": 1}]),
            // Two entries in one chunk; `id` arrives late and is taken once.
            serde_json::json!([
                {"type": "reasoning.text", "text": "a", "signature": null, "index": 2},
                {"type": "reasoning.encrypted", "data": "XX", "index": 3},
            ]),
            serde_json::json!([{"type": "reasoning.encrypted", "data": "YY", "id": "e1", "index": 3}]),
            serde_json::json!([{"type": "reasoning.encrypted", "data": "", "id": "ignored", "index": 3}]),
            // An earlier index again: joins its own entry, not the last.
            serde_json::json!([{"type": "reasoning.summary", "summary": " Done.", "index": 1}]),
            // Not an array, and not an object: dropped.
            serde_json::json!("text"),
            serde_json::json!([7]),
        ] {
            join_reasoning_details(&mut kept, Some(&chunk));
        }
        join_reasoning_details(&mut kept, None);
        assert_eq!(
            serde_json::Value::Array(kept),
            serde_json::json!([
                {"type": "reasoning.summary", "summary": "Plan: look it up.", "index": 0},
                {"type": "reasoning.summary", "summary": "Then answer. Done.", "index": 1},
                {"type": "reasoning.text", "text": "a", "signature": null, "index": 2},
                {"type": "reasoning.encrypted", "data": "XXYY", "id": "e1", "index": 3},
            ])
        );

        // Without an index (absent or null) only the last entry is continued.
        let mut kept = Vec::new();
        for chunk in [
            serde_json::json!([{"type": "reasoning.text", "text": "a"}]),
            serde_json::json!([{"type": "reasoning.text", "text": "b", "index": null}]),
            serde_json::json!([{"type": "reasoning.encrypted", "data": "X"}]),
            serde_json::json!([{"type": "reasoning.text", "text": "c"}]),
        ] {
            join_reasoning_details(&mut kept, Some(&chunk));
        }
        assert_eq!(
            serde_json::Value::Array(kept),
            serde_json::json!([
                {"type": "reasoning.text", "text": "ab", "index": null},
                {"type": "reasoning.encrypted", "data": "X"},
                {"type": "reasoning.text", "text": "c"},
            ])
        );
    }

    /// Only what a string cannot carry is stored, and it is read back only
    /// for the origin it was stored with.
    #[test]
    fn reasoning_details_are_stored_when_a_string_cannot_carry_them() {
        let plain = [serde_json::json!({"type": "reasoning.text", "text": "a", "signature": null})];
        assert!(stored_reasoning_details(&plain, "here m").is_none());
        assert!(stored_reasoning_details(&[], "here m").is_none());
        let redacted = [serde_json::json!({"type": "reasoning.encrypted", "data": "[REDACTED]"})];
        assert!(stored_reasoning_details(&redacted, "here m").is_none());
        let redacted =
            [serde_json::json!({"type": "reasoning.encrypted", "data": "[REDACTED][REDACTED]"})];
        assert!(stored_reasoning_details(&redacted, "here m").is_none());

        let signed = [serde_json::json!({"type": "reasoning.text", "text": "a", "signature": "s"})];
        let stored = stored_reasoning_details(&signed, "here m").unwrap();
        assert_eq!(
            replayed_reasoning_details(&stored, "here m").unwrap(),
            signed
        );
        assert!(replayed_reasoning_details(&stored, "here other").is_none());
        assert!(replayed_reasoning_details("not json", "here m").is_none());
        assert!(replayed_reasoning_details("{}", "here m").is_none());
    }

    /// OpenRouter replays a plain thinking block as `reasoning_content`
    /// with tools, and nothing without them.
    #[test]
    fn openrouter_replays_reasoning_with_tools_only() {
        let openrouter = ModelConfig::openai_compat(
            "https://openrouter.ai/api/v1",
            "deepseek/deepseek-v4.1-flash",
            "openrouter",
            OpenAiCompat::openrouter(),
        );
        let body = history_body(&openrouter, thinking_tool_history(), true);
        assert_eq!(
            body["messages"][1]["reasoning_content"],
            "Need the date first."
        );
        assert_eq!(
            body["messages"][3]["reasoning_content"],
            "Have the date. Answer now."
        );
        let body = history_body(&openrouter, thinking_tool_history(), false);
        let sent = body.to_string();
        assert!(!sent.contains("reasoning_content"), "{body}");
        assert!(!sent.contains("reasoning_details"), "{body}");
    }

    /// A DeepSeek request is unchanged by a block that holds another
    /// endpoint's structured reasoning: its text goes back as before.
    #[test]
    fn deepseek_still_replays_the_text_of_a_block_with_stored_details() {
        let deepseek = ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro");
        let signed = [serde_json::json!({"type": "reasoning.text", "text": "a", "signature": "s"})];
        let mut history = thinking_tool_history();
        if let Message::Assistant { content, .. } = &mut history[1] {
            if let Content::Thinking {
                redacted,
                redacted_protocol,
                ..
            } = &mut content[0]
            {
                *redacted = stored_reasoning_details(&signed, "elsewhere m");
                *redacted_protocol = Some(ApiProtocol::OpenAiCompletions);
            }
        }
        let body = history_body(&deepseek, history, true);
        assert_eq!(
            body["messages"][1]["reasoning_content"],
            "Need the date first."
        );
        assert!(!body.to_string().contains("reasoning_details"), "{body}");
    }

    #[test]
    fn test_replays_reasoning_content_is_deepseek_and_openrouter_only_among_presets() {
        assert!(OpenAiCompat::deepseek().replays_reasoning_content);
        assert!(!OpenAiCompat::deepseek().replays_reasoning_details);
        assert!(OpenAiCompat::openrouter().replays_reasoning_content);
        assert!(OpenAiCompat::openrouter().replays_reasoning_details);
        for compat in [
            OpenAiCompat::default(),
            OpenAiCompat::openai(),
            OpenAiCompat::meta(),
            OpenAiCompat::xai(),
            OpenAiCompat::groq(),
            OpenAiCompat::cerebras(),
            OpenAiCompat::mistral(),
            OpenAiCompat::zai(),
            OpenAiCompat::minimax(),
            OpenAiCompat::qwen(),
        ] {
            assert!(!compat.replays_reasoning_content);
            assert!(!compat.replays_reasoning_details);
        }
        // A config persisted before the flag existed still deserializes.
        let mut v = serde_json::to_value(OpenAiCompat::deepseek()).unwrap();
        v.as_object_mut()
            .unwrap()
            .remove("replays_reasoning_content");
        let back: OpenAiCompat = serde_json::from_value(v).unwrap();
        assert!(!back.replays_reasoning_content);
    }

    #[test]
    fn test_xai_sends_reasoning_effort() {
        // docs.x.ai reasoning guide: grok-4.5/4.6/4.7 take reasoning_effort
        // low/medium/high, plus xhigh on 4.6+; older models treat xhigh as
        // high rather than rejecting it, so the preset's ceiling is XHigh.
        let xai = ModelConfig::xai("grok-4.7", "Grok 4.7");
        assert_eq!(effort_for(&xai, ThinkingLevel::Minimal), "low");
        assert_eq!(effort_for(&xai, ThinkingLevel::Low), "low");
        assert_eq!(effort_for(&xai, ThinkingLevel::Medium), "medium");
        assert_eq!(effort_for(&xai, ThinkingLevel::High), "high");
        assert_eq!(effort_for(&xai, ThinkingLevel::XHigh), "xhigh");
        // xAI has no `max` rung: Max stops at the ceiling.
        assert_eq!(effort_for(&xai, ThinkingLevel::Max), "xhigh");
        let (config, compat) = thinking_config(&xai, ThinkingLevel::High);
        let body = build_request_body(&config, &xai, &compat);
        // xAI has no DeepSeek-style thinking toggle.
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn test_xai_off_omits_reasoning_effort() {
        // Reasoning cannot be disabled on xAI: Off sends nothing and the model
        // runs at its default (high). No invented "none" value.
        let xai = ModelConfig::xai("grok-4.7", "Grok 4.7");
        let (config, compat) = thinking_config(&xai, ThinkingLevel::Off);
        let body = build_request_body(&config, &xai, &compat);
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("thinking").is_none());
    }
}

//! Anthropic Claude provider (Messages API with streaming)

use super::openai_compat::null_as_zero;
use super::tool_args::UNPARSED_ARGUMENTS_KEY;
use super::traits::*;
use crate::provider::ApiProtocol;
use crate::types::*;
use futures::StreamExt;
use reqwest_eventsource::Event;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;
use tracing::{debug, warn};

const API_URL: &str = "https://api.anthropic.com/v1/messages";
const API_VERSION: &str = "2023-06-01";

/// Trim a model-supplied string for inclusion in an error or log line.
///
/// The accumulator can be a whole `max_tokens` worth of JSON — a truncated file
/// write or a base64 blob. That string reaches `on_error`, the assistant
/// message, session JSONL, and (via `SubAgentTool`) the parent model's context,
/// so quoting it whole floods every one of them.
fn truncate_for_error(s: &str) -> String {
    const MAX: usize = 200;
    if s.chars().count() <= MAX {
        return s.to_string();
    }
    let head: String = s.chars().take(MAX).collect();
    format!("{head}\u{2026} ({} bytes total)", s.len())
}

/// Redact first, so truncating cannot leave a prefix of a secret in a log line.
fn redacted_preview(redactor: &Redactor, s: &str) -> String {
    truncate_for_error(&redactor.redact(s))
}

/// Map an Anthropic `stop_reason` onto [`StopReason`], recording a diagnosis for
/// the terminal ones that carry one.
///
/// Every documented value is listed explicitly. A catch-all that silently means
/// "finished normally" is how `end_turn` — the ordinary completion — would land
/// in the unknown arm and warn on every healthy turn, and how a resumable state
/// would be handed back as a finished answer.
fn map_stop_reason(reason: &str, error_message: &mut Option<String>) -> StopReason {
    match reason {
        "end_turn" | "stop_sequence" => StopReason::Stop,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::Length,
        "model_context_window_exceeded" => {
            // In-stream overflow (HTTP 200). Map to the same Error +
            // overflow-phrase shape as an HTTP 400 overflow so
            // `Message::is_context_overflow()` and compaction-retry hooks keep
            // working.
            warn!("Anthropic context window exceeded mid-stream");
            *error_message = Some("model_context_window_exceeded".into());
            StopReason::Error
        }
        "refusal" => {
            warn!("Anthropic declined the request (stop_reason=refusal)");
            *error_message =
                Some("Request declined by the model's safety system (stop_reason: refusal)".into());
            StopReason::Refusal
        }
        "pause_turn" => {
            // The model paused mid-turn and expects the conversation to be
            // re-sent to continue — emitted when a server-side tool loop hits
            // its iteration limit. There is no resume path here, so reporting
            // it as a normal stop would hand back a truncated answer as though
            // it were complete.
            warn!("Anthropic paused the turn (stop_reason=pause_turn); response is incomplete");
            *error_message = Some(
                "Anthropic paused the turn (stop_reason: pause_turn); the response is \
                 incomplete and must be resumed by re-sending the conversation"
                    .into(),
            );
            StopReason::Error
        }
        other => {
            warn!("unrecognized Anthropic stop_reason '{other}'; treating it as a normal stop");
            StopReason::Stop
        }
    }
}

/// Resolve the request URL: `{base_url}/messages` when a `ModelConfig` is set
/// (e.g. a gateway like OpenCode Zen), the official endpoint otherwise.
fn request_url(config: &StreamConfig) -> String {
    match &config.model_config {
        Some(mc) => {
            let base = mc.base_url.trim_end_matches('/');
            // Configs created before 0.9.0 carry the un-versioned official
            // host (base_url used to be ignored); keep them working.
            if base == "https://api.anthropic.com" {
                API_URL.to_string()
            } else {
                format!("{}/messages", base)
            }
        }
        None => API_URL.to_string(),
    }
}

/// Effective Anthropic quirk flags. `None` means current-generation defaults.
fn anthropic_compat(config: &StreamConfig) -> crate::provider::AnthropicCompat {
    config
        .model_config
        .as_ref()
        .and_then(|mc| mc.anthropic.clone())
        .unwrap_or_default()
}

pub struct AnthropicProvider;

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl StreamProvider for AnthropicProvider {
    fn protocol(&self) -> Option<crate::provider::ApiProtocol> {
        Some(crate::provider::ApiProtocol::AnthropicMessages)
    }

    async fn stream(
        &self,
        config: StreamConfig,
        tx: mpsc::UnboundedSender<StreamEvent>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Message, ProviderError> {
        let is_oauth = config.api_key.contains("sk-ant-oat");
        let redactor = Redactor::for_config(&config);
        let body = build_request_body(&config, is_oauth);
        let url = request_url(&config);
        debug!(
            "Anthropic request: model={}, url={}, oauth={}",
            config.model,
            redactor.redact(&url),
            is_oauth
        );
        let client = super::http_client()?;
        let mut builder = client
            .post(&url)
            .header("anthropic-version", API_VERSION)
            .header("content-type", "application/json");

        // Custom headers from ModelConfig. A user-supplied `authorization`
        // header takes over auth entirely (bring-your-own-token gateways).
        let mut user_auth = false;
        if let Some(mc) = &config.model_config {
            for (key, value) in &mc.headers {
                if key.eq_ignore_ascii_case("authorization") {
                    user_auth = true;
                }
                builder = builder.header(key, value);
            }
        }

        let compat = anthropic_compat(&config);
        if user_auth {
            // Auth fully managed via ModelConfig.headers.
        } else if is_oauth {
            // OAuth token — Bearer auth with Claude Code identity headers
            builder = builder
                .header("authorization", format!("Bearer {}", config.api_key))
                .header(
                    "anthropic-beta",
                    "claude-code-20250219,oauth-2025-04-20,fine-grained-tool-streaming-2025-05-14",
                )
                .header("anthropic-dangerous-direct-browser-access", "true")
                .header("user-agent", "claude-cli/2.1.2 (external, cli)")
                .header("x-app", "cli");
        } else if compat.bearer_auth {
            // OpenAI-style gateway speaking the Anthropic protocol
            if !config.api_key.is_empty() {
                builder = builder.header("authorization", format!("Bearer {}", config.api_key));
            }
        } else if !config.api_key.is_empty() {
            builder = builder.header("x-api-key", &config.api_key);
        }

        let request = builder.json(&body);

        let mut es = super::sse::open_event_source(request)?;

        let mut content: Vec<Content> = Vec::new();
        let mut usage = Usage::default();
        let mut stop_reason = StopReason::Stop;
        // Whether a `message_delta` carrying a terminal `stop_reason` arrived —
        // i.e. the model finished, even if `message_stop` never shows up. Gates
        // the terminator-less-close guard below. Deliberately not set by a
        // delta without a stop_reason: that proves nothing about completeness.
        let mut saw_stop_reason = false;
        let mut error_message: Option<String> = None;
        // Anthropic's block `index` → position in `content`. A block this
        // provider does not surface gets no entry and no placeholder, so the
        // blocks after it keep their order and their deltas still land on
        // the right block.
        let mut positions: HashMap<u64, usize> = HashMap::new();
        // Blocks that were skipped at `content_block_start` (already warned
        // about), so their deltas and stop are dropped quietly.
        let mut skipped: HashSet<u64> = HashSet::new();
        let mut warned: HashSet<String> = HashSet::new();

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
                        Some(Ok(Event::Open)) => {}
                        Some(Ok(Event::Message(msg))) => {
                            match msg.event.as_str() {
                                "message_start" => {
                                    if let Ok(data) = serde_json::from_str::<AnthropicMessageStart>(&msg.data) {
                                        usage.input = data.message.usage.input_tokens;
                                        usage.cache_read = data.message.usage.cache_read_input_tokens;
                                        usage.cache_write = data.message.usage.cache_creation_input_tokens;
                                    }
                                }
                                "content_block_start" => match serde_json::from_str::<AnthropicContentBlockStart>(&msg.data) {
                                    Err(e) => warn!(
                                        "content_block_start does not parse ({}); the block is dropped: {}",
                                        redactor.redact(&e.to_string()),
                                        redacted_preview(&redactor, &msg.data)
                                    ),
                                    Ok(data) if positions.contains_key(&data.index) || skipped.contains(&data.index) => warn!(
                                        "duplicate content_block_start for block {}; ignored",
                                        data.index
                                    ),
                                    Ok(data) => {
                                        let idx = data.index;
                                        let ci = content.len();
                                        match start_block(data.content_block) {
                                            StartedBlock::Content(block) => {
                                                if let Content::ToolCall { id, name, .. } = &block {
                                                    let _ = tx.send(StreamEvent::ToolCallStart {
                                                        content_index: ci,
                                                        id: id.clone(),
                                                        name: name.clone(),
                                                    });
                                                }
                                                content.push(block);
                                                positions.insert(idx, ci);
                                            }
                                            StartedBlock::Skipped { key, reason } => {
                                                skipped.insert(idx);
                                                warn_once(&mut warned, key, || {
                                                    format!(
                                                        "Anthropic: skipping content block {idx}: {}",
                                                        redactor.redact(&reason)
                                                    )
                                                });
                                            }
                                        }
                                    }
                                },
                                "content_block_delta" => match serde_json::from_str::<AnthropicContentBlockDelta>(&msg.data) {
                                    Err(e) => warn!(
                                        "content_block_delta does not parse ({}); the delta is dropped: {}",
                                        redactor.redact(&e.to_string()),
                                        redacted_preview(&redactor, &msg.data)
                                    ),
                                    Ok(data) => match positions.get(&data.index).copied() {
                                        None => {
                                            let idx = data.index;
                                            if !skipped.contains(&idx) {
                                                warn_once(&mut warned, format!("orphan:{idx}"), || {
                                                    format!("content_block_delta for block {idx}, which never started; dropped")
                                                });
                                            }
                                        }
                                        Some(idx) => match parse_delta(data.delta) {
                                            Err(DeltaError::Unknown(kind)) => {
                                                warn_once(&mut warned, format!("delta:{kind}"), || {
                                                    format!("Anthropic: dropping `{kind}` deltas (not surfaced by this provider)")
                                                });
                                            }
                                            Err(DeltaError::Malformed(e)) => warn!(
                                                "content_block_delta for block {} does not parse ({}); dropped",
                                                data.index,
                                                redactor.redact(&e.to_string())
                                            ),
                                            Ok(AnthropicDelta::TextDelta { text }) => {
                                                if let Some(Content::Text { text: ref mut t }) = content.get_mut(idx) {
                                                    t.push_str(&text);
                                                }
                                                let _ = tx.send(StreamEvent::TextDelta {
                                                    content_index: idx,
                                                    delta: text,
                                                });
                                            }
                                            Ok(AnthropicDelta::ThinkingDelta { thinking }) => {
                                                if let Some(Content::Thinking { thinking: ref mut t, .. }) = content.get_mut(idx) {
                                                    t.push_str(&thinking);
                                                }
                                                let _ = tx.send(StreamEvent::ThinkingDelta {
                                                    content_index: idx,
                                                    delta: thinking,
                                                });
                                            }
                                            Ok(AnthropicDelta::InputJsonDelta { partial_json }) => {
                                                // Accumulate JSON into a buffer for this tool call
                                                if let Some(Content::ToolCall { ref mut arguments, .. }) = content.get_mut(idx) {
                                                    // Append to string buffer stored in arguments
                                                    // We accumulate the raw JSON string and parse it at content_block_stop
                                                    let buf = arguments
                                                        .as_object_mut()
                                                        .and_then(|o| o.get_mut(UNPARSED_ARGUMENTS_KEY))
                                                        .and_then(|v| v.as_str().map(|s| s.to_string()));
                                                    let new_buf = format!("{}{}", buf.unwrap_or_default(), partial_json);
                                                    if let Some(obj) = arguments.as_object_mut() {
                                                        obj.insert(UNPARSED_ARGUMENTS_KEY.into(), serde_json::Value::String(new_buf));
                                                    }
                                                }
                                                let _ = tx.send(StreamEvent::ToolCallDelta {
                                                    content_index: idx,
                                                    delta: partial_json,
                                                });
                                            }
                                            Ok(AnthropicDelta::SignatureDelta { signature }) => {
                                                if let Some(Content::Thinking { signature: ref mut s, .. }) = content.get_mut(idx) {
                                                    *s = Some(signature);
                                                }
                                            }
                                        },
                                    },
                                },
                                "content_block_stop" => match serde_json::from_str::<serde_json::Value>(&msg.data) {
                                    // Skipping this silently would leave a tool
                                    // call's accumulator unparsed *and* never emit
                                    // ToolCallEnd, so a UI tracking the call's
                                    // lifecycle hangs it open forever.
                                    Err(e) => warn!(
                                        "content_block_stop body is not JSON ({}); \
                                         any tool call it closes is left unfinalized: {}",
                                        redactor.redact(&e.to_string()),
                                        redacted_preview(&redactor, &msg.data)
                                    ),
                                    Ok(data) => match data["index"].as_u64() {
                                        // Defaulting to 0 would close the wrong
                                        // block: block 0 gets block N's arguments
                                        // and block N keeps its raw accumulator.
                                        None => warn!(
                                            "content_block_stop without a numeric index; \
                                             refusing to guess which block it closes: {}",
                                            redacted_preview(&redactor, &msg.data)
                                        ),
                                        // A block that was skipped at its start (or
                                        // never started) has nothing to close.
                                        Some(idx) => if let Some(idx) = positions.get(&idx).copied() {
                                            // A block whose accumulator does not
                                            // parse is left carrying it. The sweep
                                            // after the loop is what fails the
                                            // turn — doing it here would miss the
                                            // blocks this arm never reaches (a
                                            // non-JSON stop event, or one with no
                                            // index), which leak the same way.
                                            if let Some(Content::ToolCall { name, arguments, .. }) = content.get_mut(idx) {
                                                if let Some(partial) = arguments.as_object()
                                                    .and_then(|o| o.get(UNPARSED_ARGUMENTS_KEY))
                                                    .and_then(|v| v.as_str())
                                                    .map(|s| s.to_string())
                                                {
                                                    match resolve_tool_arguments(&partial) {
                                                        Some(parsed) => *arguments = parsed,
                                                        None => warn!(
                                                            "tool call `{}` has arguments that are not a JSON object (malformed, or another JSON value): {}",
                                                            name,
                                                            redacted_preview(&redactor, &partial)
                                                        ),
                                                    }
                                                }
                                            }
                                            let _ = tx.send(StreamEvent::ToolCallEnd { content_index: idx });
                                        } else if !skipped.contains(&idx) {
                                            debug!("content_block_stop for block {idx}, which never started");
                                        },
                                    },
                                },
                                "message_delta" => {
                                    if let Ok(data) = serde_json::from_str::<AnthropicMessageDelta>(&msg.data) {
                                        // Only a delta that actually carried a
                                        // terminal stop_reason proves the response
                                        // is finished. An intermediate delta (usage
                                        // update, empty `delta`) parses fine and
                                        // must NOT arm the clean-EOF guard.
                                        // A delta with no stop_reason leaves the
                                        // current one alone — overwriting it would
                                        // clobber a terminal reason an earlier
                                        // delta already set. Only a delta that
                                        // actually carried one proves the response
                                        // is finished, so only that arms the
                                        // clean-EOF guard.
                                        if let Some(reason) = data.delta.stop_reason.as_deref() {
                                            saw_stop_reason = true;
                                            stop_reason =
                                                map_stop_reason(reason, &mut error_message);
                                        }
                                        // A usage-less delta must not zero a real
                                        // count: `AnthropicUsage` defaults every
                                        // field, so an absent block would otherwise
                                        // overwrite the output tokens with 0.
                                        if let Some(delta_usage) = data.usage {
                                            usage.output = delta_usage.output_tokens;
                                            // Its counts are cumulative: a
                                            // non-zero restatement wins (zero
                                            // is indistinguishable from absent).
                                            for (count, total) in [
                                                (delta_usage.input_tokens, &mut usage.input),
                                                (delta_usage.cache_read_input_tokens, &mut usage.cache_read),
                                                (delta_usage.cache_creation_input_tokens, &mut usage.cache_write),
                                            ] {
                                                if count > 0 {
                                                    *total = count;
                                                }
                                            }
                                        }
                                    }
                                }
                                "message_stop" => break,
                                "ping" => {}
                                "error" => {
                                    let provider_err = classify_sse_error_event_redacted(&msg.data, &redactor);
                                    warn!("Anthropic stream error: {}", provider_err);
                                    return Err(provider_err);
                                }
                                other => {
                                    debug!("Unknown Anthropic event: {}", other);
                                }
                            }
                        }
                        // A gateway can deliver a complete response and then
                        // close without the `message_stop` terminator —
                        // `message_delta` already carried stop_reason and
                        // usage, so the message is whole. Treat as clean EOF;
                        // classifying it would make it retryable (Network) and
                        // re-bill a finished response. Same shape as the
                        // openai_compat DONE-less guard (#76).
                        Some(Err(reqwest_eventsource::Error::StreamEnded)) if saw_stop_reason => {
                            // A stop_reason arrived, but a tool_use block may
                            // still be unterminated: `content_block_stop` is
                            // what parses the accumulated `__partial_json`
                            // buffer into real arguments. Returning that buffer
                            // as a tool call would run the tool with the
                            // sentinel key as its input — treat as truncation.
                            if content.iter().any(|c| {
                                matches!(c, Content::ToolCall { arguments, .. }
                                    if arguments.get(UNPARSED_ARGUMENTS_KEY).is_some())
                            }) {
                                warn!(
                                    "stream ended after message_delta with an unterminated \
                                     tool_use block; treating as truncation"
                                );
                                return Err(ProviderError::Network(
                                    "stream ended with an incomplete tool_use block".into(),
                                ));
                            }
                            debug!("provider closed stream without message_stop after message_delta");
                            break;
                        }
                        Some(Err(e)) => {
                            let provider_err = classify_eventsource_error_redacted(e, &redactor).await;
                            warn!("SSE error: {}", provider_err);
                            return Err(provider_err);
                        }
                    }
                }
            }
        }

        let has_tool_calls = content
            .iter()
            .any(|c| matches!(c, Content::ToolCall { .. }));
        // Invariant: no tool call leaves this provider still carrying the
        // streaming accumulator. `content_block_stop` is what turns
        // `__partial_json` into real arguments; if it never arrived, or arrived
        // unusable (not JSON, no index, or holding JSON that does not parse),
        // the sentinel is still there — and a tool handed
        // `{"__partial_json": ...}` runs on its defaults instead of what the
        // model asked for. One sweep covers every route to that state.
        let unusable: Vec<(String, String)> = content
            .iter()
            .filter_map(|c| match c {
                Content::ToolCall {
                    name, arguments, ..
                } => arguments
                    .get(UNPARSED_ARGUMENTS_KEY)
                    .and_then(|v| v.as_str())
                    .map(|partial| (name.clone(), partial.to_string())),
                _ => None,
            })
            .collect();

        if !unusable.is_empty() {
            let detail = unusable
                .iter()
                .map(|(name, partial)| {
                    format!("`{name}` ({})", redacted_preview(&redactor, partial))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let note = format!("tool call(s) with unusable arguments, not executed: {detail}");
            // Append rather than replace: a refusal or an overflow reported by
            // `message_delta` carries its own diagnosis, and the overflow phrase
            // is what `Message::is_context_overflow()` matches on.
            error_message = Some(match error_message.take() {
                Some(existing) => format!("{existing}; {note}"),
                None => note,
            });
            // A refusal is the more specific verdict and nothing can execute
            // once the calls are gone, so leave it standing.
            if stop_reason != StopReason::Refusal {
                stop_reason = StopReason::Error;
            }
            // Every tool call goes, not just the unusable one. The turn executes
            // none of them, so any that survived would return to the API as a
            // `tool_use` with no `tool_result` and be rejected on the *next*
            // request — breaking the conversation rather than just this turn.
            // Replacing in place keeps every block at its position, so the
            // `content_index` already reported in stream events stays valid.
            for block in content.iter_mut() {
                if let Content::ToolCall { name, .. } = block {
                    let name = name.clone();
                    *block = Content::Text {
                        text: format!(
                            "[tool call `{name}` not executed: the turn failed on unusable tool arguments]"
                        ),
                    };
                }
            }
        }

        // Never let the tool-call fallback mask a refusal or an error signal.
        if has_tool_calls && !matches!(stop_reason, StopReason::Refusal | StopReason::Error) {
            stop_reason = StopReason::ToolUse;
        }

        let message = Message::Assistant {
            content,
            stop_reason,
            model: config.model.clone(),
            // Gateways that speak the Anthropic Messages protocol (OpenCode
            // Zen, Copilot) carry their own provider name for cost and session
            // attribution — don't overwrite it. Falls back to "anthropic" when
            // no ModelConfig was supplied.
            provider: config
                .model_config
                .as_ref()
                .map(|mc| mc.provider.clone())
                .unwrap_or_else(|| "anthropic".into()),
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

// ---------------------------------------------------------------------------
// Anthropic API request/response types
// ---------------------------------------------------------------------------

/// The top-level request fields this provider writes: never taken from
/// `ModelConfig::extra_body`, on any request.
///
/// A new top-level key written by `build_request_body` must be added here
/// and to the list on `ModelConfig::extra_body` (`tests/extra_body_test.rs`
/// fails otherwise).
const EXTRA_BODY_RESERVED: &[&str] = &[
    "model",
    "max_tokens",
    "stream",
    "messages",
    "system",
    "tools",
    "tool_choice",
    "thinking",
    "output_config",
    "temperature",
];

pub(super) fn build_request_body(config: &StreamConfig, is_oauth: bool) -> serde_json::Value {
    let mut messages: Vec<serde_json::Value> = Vec::new();

    for msg in &config.messages {
        match msg {
            Message::User { content, .. } => {
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": content_to_anthropic(content),
                }));
            }
            Message::Assistant { content, .. } => {
                // A refused or errored turn can leave an assistant message with
                // no serializable content; the API rejects empty assistant
                // content blocks mid-conversation, so skip such messages.
                let blocks = content_to_anthropic(content);
                if !blocks.is_empty() {
                    messages.push(serde_json::json!({
                        "role": "assistant",
                        "content": blocks,
                    }));
                }
            }
            Message::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                let result_content = if content.iter().any(|c| matches!(c, Content::Image { .. })) {
                    // Multi-content with images: use array format
                    serde_json::json!(content_to_anthropic(content))
                } else {
                    // Text-only: string shorthand, every text block joined
                    let text = super::tool_result_text(content);
                    serde_json::json!(text)
                };

                messages.push(serde_json::json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": tool_call_id,
                        "content": result_content,
                        "is_error": is_error,
                    }],
                }));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Prompt caching — place cache_control breakpoints based on CacheConfig.
    //
    // Anthropic caches the full prefix (tools → system → messages) up to each
    // breakpoint. We use up to 4 breakpoints (Anthropic's limit):
    //   1. System prompt (stable across turns)
    //   2. Last tool definition (tools rarely change)
    //   3. Second-to-last message (conversation history grows, cache the prefix)
    //   4. A bridge after a large tool batch (see `bridge_breakpoint`)
    //
    // When caching is disabled or strategy is Disabled, no markers are added.
    // -----------------------------------------------------------------------
    let cache = &config.cache_config;
    // Shared with the key-routed path so every protocol agrees on what "off"
    // means — including `Manual` with every flag false, which this match would
    // resolve to `(false, false, false)` anyway but which a protocol reading
    // only `enabled`/`Disabled` would otherwise treat as "on".
    let caching_enabled = cache.hints_enabled();
    let (cache_system, cache_tools, cache_messages) = match &cache.strategy {
        CacheStrategy::Auto => (true, true, true),
        CacheStrategy::Manual {
            cache_system,
            cache_tools,
            cache_messages,
        } => (*cache_system, *cache_tools, *cache_messages),
        // `Disabled`, and anything added later, place nothing.
        _ => (false, false, false),
    };

    // Breakpoint 3: scan backwards from second-to-last message to find one with
    // a block that takes a breakpoint (see `breakpoint_block`: not a thinking
    // block, not empty text)
    if caching_enabled && cache_messages && messages.len() >= 2 {
        let mut main = None;
        for idx in (0..messages.len() - 1).rev() {
            if let Some(block) = breakpoint_block(&mut messages[idx]) {
                block["cache_control"] = serde_json::json!({"type": "ephemeral"});
                main = Some(idx);
                break;
            }
        }
        // Breakpoint 4, the bridge. Anthropic looks back only about 20
        // content blocks from a breakpoint for an earlier cache entry. The
        // previous request's history breakpoint sat on its second-to-last
        // message, one message before where it ended (just before the newest
        // assistant message). A response with many parallel tool calls (each
        // call a block, each result its own message) moves breakpoint 3 past
        // that reach, so every turn re-wrote the whole history. A breakpoint
        // on the previous request's last message reaches its entry one
        // message back, and keeps it read.
        if let Some(main) = main {
            if let Some(bridge) = bridge_breakpoint(&messages, main) {
                if let Some(block) = breakpoint_block(&mut messages[bridge]) {
                    block["cache_control"] = serde_json::json!({"type": "ephemeral"});
                }
            }
        }
    }

    // Default max_tokens: explicit request value, then the model's configured
    // default, then a conservative fallback.
    let mut max_tokens = config
        .max_tokens
        .or(config.model_config.as_ref().map(|mc| mc.max_tokens))
        .unwrap_or(8192);
    let compat = anthropic_compat(config);
    // Legacy (budget-based) thinking requires max_tokens > budget_tokens.
    if config.thinking_level != ThinkingLevel::Off && !compat.adaptive_thinking {
        let budget = legacy_thinking_budget(config.thinking_level);
        if max_tokens <= budget {
            debug!(
                "Raising max_tokens from {} to {} to exceed the thinking budget",
                max_tokens,
                budget + 1024
            );
            max_tokens = budget + 1024;
        }
    }

    let mut body = serde_json::json!({
        "model": config.model,
        "max_tokens": max_tokens,
        "stream": true,
        "messages": messages,
    });

    // Breakpoint 1: system prompt
    if is_oauth {
        let mut system_blocks = vec![serde_json::json!({
            "type": "text",
            "text": "You are Claude Code, Anthropic's official CLI for Claude.",
        })];
        if !config.system_prompt.is_empty() {
            system_blocks.push(serde_json::json!({
                "type": "text",
                "text": config.system_prompt,
            }));
        }
        // Cache the last system block
        if caching_enabled && cache_system {
            if let Some(last) = system_blocks.last_mut() {
                last["cache_control"] = serde_json::json!({"type": "ephemeral"});
            }
        }
        body["system"] = serde_json::json!(system_blocks);
    } else if !config.system_prompt.is_empty() {
        let mut block = serde_json::json!({
            "type": "text",
            "text": config.system_prompt,
        });
        if caching_enabled && cache_system {
            block["cache_control"] = serde_json::json!({"type": "ephemeral"});
        }
        body["system"] = serde_json::json!([block]);
    }

    // Breakpoint 2: last tool definition (tools are stable between turns)
    if !config.tools.is_empty() {
        let mut tools: Vec<serde_json::Value> = config
            .tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();
        if caching_enabled && cache_tools {
            if let Some(last_tool) = tools.last_mut() {
                last_tool["cache_control"] = serde_json::json!({"type": "ephemeral"});
            }
        }
        body["tools"] = serde_json::json!(tools);
    }

    // `output_config` collects every key this request sends there — the
    // native structured-output `format` and the adaptive-thinking `effort` —
    // so neither overwrites the other.
    let mut output_config = serde_json::Map::new();

    // Structured outputs, two ways:
    // - native (`AnthropicCompat::native_structured_output`): the API
    //   constrains the reply text to the schema via `output_config.format`.
    //   No tool is added or forced, so this also works on models that reject
    //   forced `tool_choice` (Fable 5.1, Opus 5.5) and composes with thinking.
    // - tool-forcing (default): append a synthetic tool built from the schema
    //   and force the model to call it. The loop unwraps the forced call back
    //   into plain text (`unwrap_structured_tool_call`).
    let forced_structured_tool = config.output_schema.is_some() && !compat.native_structured_output;
    if let Some(schema) = &config.output_schema {
        if compat.native_structured_output {
            output_config.insert(
                "format".into(),
                serde_json::json!({ "type": "json_schema", "schema": schema.schema }),
            );
        } else {
            let synthetic = serde_json::json!({
                "name": schema.name,
                "description": "Produce the final answer in the required schema.",
                "input_schema": schema.schema,
            });
            match body.get_mut("tools").and_then(|v| v.as_array_mut()) {
                Some(arr) => arr.push(synthetic),
                None => body["tools"] = serde_json::json!([synthetic]),
            }
            body["tool_choice"] = serde_json::json!({ "type": "tool", "name": schema.name });
        }
    }

    // Forced tool_choice and extended thinking are mutually exclusive at the
    // API level — a tool-forced structured-output request wins and thinking
    // is skipped for this call (warned, not silent). The native path forces
    // nothing, so thinking proceeds as requested.
    let thinking_requested = config.thinking_level != ThinkingLevel::Off;
    if thinking_requested && forced_structured_tool {
        tracing::warn!(
            "structured outputs force tool_choice, which Anthropic rejects with \
             extended thinking; thinking is disabled for this request"
        );
    }
    if thinking_requested && !forced_structured_tool {
        if compat.adaptive_thinking {
            // Current generation (Claude 4.6+ / Fable 5): adaptive thinking with
            // an effort hint. Budget-based thinking is deprecated on 4.6 and
            // rejected with a 400 from 4.7 on.
            // A level the model lacks is clamped down per the compat flags
            // (`xhigh` arrived with 4.7, `max` with 4.6; #498), with a
            // one-time warning. Not `Off` and adaptive, so always `Some`.
            let effort = compat.effort_or_warn(&config.model, config.thinking_level);
            debug_assert!(effort.is_some(), "adaptive thinking carries an effort");
            body["thinking"] = serde_json::json!({ "type": "adaptive" });
            if let Some(effort) = effort {
                output_config.insert("effort".into(), serde_json::json!(effort));
            }
        } else {
            body["thinking"] = serde_json::json!({
                "type": "enabled",
                "budget_tokens": legacy_thinking_budget(config.thinking_level),
            });
        }
    }
    if !output_config.is_empty() {
        body["output_config"] = serde_json::Value::Object(output_config);
    }

    if let Some(temp) = config.temperature {
        body["temperature"] = serde_json::json!(temp);
    }

    super::merge_extra_body(
        config.model_config.as_ref(),
        &mut body,
        "Anthropic Messages",
        EXTRA_BODY_RESERVED,
    );

    body
}

/// Budget tokens for legacy (pre-4.6) extended thinking. The API requires a
/// minimum of 1024. (`Off` returns 0 but never reaches a thinking-enabled
/// request — all call sites guard on `!= ThinkingLevel::Off`.)
///
/// `Max` is 30,720 rather than a rounder 32K: the first-party request raises
/// `max_tokens` to `budget + 1024` when it is too small, and the smallest
/// output ceiling among budget-thinking models is Opus 4/4.1's 32,000 — so
/// 30,720 + 1,024 still fits where 32,768 + 1,024 would be rejected. Also used
/// by Bedrock, which raises `maxTokens` the same way.
pub(crate) fn legacy_thinking_budget(level: ThinkingLevel) -> u32 {
    match level {
        ThinkingLevel::Off => 0,
        ThinkingLevel::Minimal | ThinkingLevel::Low => 1024,
        ThinkingLevel::Medium => 2048,
        ThinkingLevel::High => 8192,
        ThinkingLevel::XHigh => 16_384,
        ThinkingLevel::Max => 30_720,
    }
}

fn content_to_anthropic(content: &[Content]) -> Vec<serde_json::Value> {
    content
        .iter()
        .filter(|c| !matches!(c, Content::Text { text } if text.is_empty()))
        // Redacted reasoning is replayed only if this API produced it. Any
        // other (Bedrock's `redactedContent`, or data of unknown origin) is
        // opaque here; replaying it as a `thinking` block would send empty
        // text with a bogus signature.
        .filter(|c| {
            let foreign = matches!(
                c,
                Content::Thinking {
                    redacted: Some(_),
                    ..
                }
            ) && c.redacted_for(ApiProtocol::AnthropicMessages).is_none();
            if foreign {
                debug!("skipping a redacted thinking block from another provider");
            }
            !foreign
        })
        .map(|c| match c {
            Content::Text { text } => serde_json::json!({"type": "text", "text": text}),
            // Anthropic's own `redacted_thinking`, sent back unmodified and in
            // place: the API rejects a tool-use turn whose thinking blocks
            // (redacted ones included) were dropped, reordered or edited.
            Content::Thinking {
                redacted: Some(data),
                ..
            } => serde_json::json!({"type": "redacted_thinking", "data": data}),
            Content::Image { data, mime_type } => serde_json::json!({
                "type": "image",
                "source": {"type": "base64", "media_type": mime_type, "data": data},
            }),
            Content::Thinking {
                thinking,
                signature,
                ..
            } => serde_json::json!({
                "type": "thinking",
                "thinking": thinking,
                "signature": signature.as_deref().unwrap_or(""),
            }),
            Content::ToolCall {
                id,
                name,
                arguments,
                ..
            } => serde_json::json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": arguments,
            }),
        })
        .collect()
}

// Anthropic SSE event types
#[derive(Deserialize)]
struct AnthropicMessageStart {
    message: AnthropicMessageInfo,
}

#[derive(Deserialize)]
struct AnthropicMessageInfo {
    usage: AnthropicUsage,
}

/// Content blocks from the bridge to the main breakpoint past which the
/// previous request's cache entry may be out of reach (Anthropic documents
/// about 20; a margin below that costs at most one small cache write).
const BRIDGE_DISTANCE: usize = 16;

/// Whether a content block may carry `cache_control`. Anthropic takes it on
/// text, image, document, tool-use and tool-result blocks and answers 400 for
/// one on a `thinking` or `redacted_thinking` block ("thinking.cache_control:
/// Extra inputs are not permitted"). The request is rebuilt the same way every
/// turn, so one such marker failed every later request of the session. Empty
/// text is refused as well. An allow-list, so a block type added later gets
/// no marker until it is known to take one.
fn takes_breakpoint(block: &serde_json::Value) -> bool {
    match block.get("type").and_then(|t| t.as_str()) {
        Some("text") => !block
            .get("text")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .is_empty(),
        Some("image" | "document" | "tool_use" | "tool_result") => true,
        _ => false,
    }
}

/// Position of the block of `message` a breakpoint goes on: its last block
/// that takes one. An assistant message that ends in thinking (a refused or
/// interrupted turn that kept only its reasoning after some text) is marked
/// on the block before; the prefix cached is then that much shorter. `None`
/// when no block takes one (a thinking-only message, or no content).
fn breakpoint_position(message: &serde_json::Value) -> Option<usize> {
    message["content"]
        .as_array()?
        .iter()
        .rposition(takes_breakpoint)
}

/// The block of `message` a breakpoint goes on (see [`breakpoint_position`]).
fn breakpoint_block(message: &mut serde_json::Value) -> Option<&mut serde_json::Value> {
    let position = breakpoint_position(message)?;
    message["content"].as_array_mut()?.get_mut(position)
}

/// Where the bridge breakpoint goes: the message just before the newest
/// assistant message (the previous request's last message, one past its
/// history breakpoint), when the blocks from it to the main breakpoint at
/// `main` are [`BRIDGE_DISTANCE`] or more. `None` when no bridge is needed or
/// that message has no block that takes a breakpoint.
fn bridge_breakpoint(messages: &[serde_json::Value], main: usize) -> Option<usize> {
    let newest_assistant = messages[..=main]
        .iter()
        .rposition(|m| m["role"] == "assistant")?;
    let bridge = newest_assistant.checked_sub(1)?;
    let blocks: usize = messages[bridge..=main]
        .iter()
        .map(|m| m["content"].as_array().map_or(0, Vec::len))
        .sum();
    (blocks >= BRIDGE_DISTANCE && breakpoint_position(&messages[bridge]).is_some())
        .then_some(bridge)
}

/// Every count tolerates `null` as well as a missing key (the API types make
/// them nullable): a plain `u64` failed the whole event on `null`, and the
/// event was then skipped without a word — usage read as 0, and a
/// message_delta's stop_reason was lost with it.
#[derive(Deserialize, Default)]
struct AnthropicUsage {
    #[serde(default, deserialize_with = "null_as_zero")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    output_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    cache_read_input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    cache_creation_input_tokens: u64,
}

/// `content_block_start`. The block stays raw JSON until [`start_block`]
/// looks at its `type`, so a type this provider does not know is reported by
/// name instead of failing the whole event.
#[derive(Deserialize)]
struct AnthropicContentBlockStart {
    index: u64,
    content_block: serde_json::Value,
}

/// The `content_block` types this provider surfaces. A block's opening
/// `text` / `thinking` is not read: the API sends it empty and fills it
/// with deltas.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum AnthropicContentBlock {
    #[serde(rename = "text")]
    Text {},
    #[serde(rename = "thinking")]
    Thinking {},
    /// Safety-redacted reasoning. `data` is opaque and arrives whole here:
    /// the API defines no delta type for it (the SDKs' delta union is text,
    /// input JSON, citations, thinking and signature), so the block is
    /// complete at its start.
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "tool_use")]
    ToolUse { id: String, name: String },
}

enum StartedBlock {
    Content(Content),
    /// Not surfaced; `key` deduplicates the warning within a stream.
    Skipped {
        key: String,
        reason: String,
    },
}

/// Turn a `content_block_start` payload into the block it opens.
///
/// Types added to the API later (and server-side blocks this provider never
/// requests, such as `server_tool_use` or `fallback`) are skipped by name.
fn start_block(block: serde_json::Value) -> StartedBlock {
    let kind = block
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("<missing type>")
        .to_string();
    match serde_json::from_value::<AnthropicContentBlock>(block) {
        Ok(AnthropicContentBlock::Text {}) => StartedBlock::Content(Content::Text {
            text: String::new(),
        }),
        Ok(AnthropicContentBlock::Thinking {}) => {
            StartedBlock::Content(Content::thinking(String::new()))
        }
        Ok(AnthropicContentBlock::RedactedThinking { data }) => StartedBlock::Content(
            Content::thinking_redacted(ApiProtocol::AnthropicMessages, data),
        ),
        Ok(AnthropicContentBlock::ToolUse { id, name }) => {
            StartedBlock::Content(Content::ToolCall {
                provider_metadata: None,
                id,
                name,
                arguments: serde_json::Value::Object(Default::default()),
            })
        }
        Err(_) if !KNOWN_BLOCK_TYPES.contains(&kind.as_str()) => StartedBlock::Skipped {
            reason: format!("`{kind}` blocks are not surfaced by this provider"),
            key: format!("block:{kind}"),
        },
        Err(e) => StartedBlock::Skipped {
            reason: format!("malformed `{kind}` block ({e})"),
            key: format!("malformed:{kind}"),
        },
    }
}

const KNOWN_BLOCK_TYPES: &[&str] = &["text", "thinking", "redacted_thinking", "tool_use"];

/// Log `message` the first time `key` is seen in this stream.
fn warn_once(warned: &mut HashSet<String>, key: String, message: impl FnOnce() -> String) {
    if warned.insert(key) {
        warn!("{}", message());
    }
}

#[derive(Deserialize)]
struct AnthropicContentBlockDelta {
    index: u64,
    delta: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
#[allow(clippy::enum_variant_names)]
enum AnthropicDelta {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta { thinking: String },
    #[serde(rename = "input_json_delta")]
    InputJsonDelta { partial_json: String },
    #[serde(rename = "signature_delta")]
    SignatureDelta { signature: String },
}

enum DeltaError {
    /// A delta type this provider does not surface (`citations_delta`, and
    /// types added to the API later), by name.
    Unknown(String),
    /// A known delta type whose payload does not parse.
    Malformed(serde_json::Error),
}

fn parse_delta(delta: serde_json::Value) -> Result<AnthropicDelta, DeltaError> {
    let kind = delta
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("<missing type>")
        .to_string();
    serde_json::from_value(delta).map_err(|e| {
        if KNOWN_DELTA_TYPES.contains(&kind.as_str()) {
            DeltaError::Malformed(e)
        } else {
            DeltaError::Unknown(kind)
        }
    })
}

const KNOWN_DELTA_TYPES: &[&str] = &[
    "text_delta",
    "thinking_delta",
    "input_json_delta",
    "signature_delta",
];

#[derive(Deserialize)]
struct AnthropicMessageDelta {
    delta: AnthropicMessageDeltaInner,
    // Gateways relaying this protocol sometimes omit `usage` on message_delta.
    // Without the default the whole event fails to parse, silently dropping the
    // stop_reason it carried (downgrading tool_use/max_tokens/refusal to Stop).
    // `Option` rather than a defaulted struct so an absent block is
    // distinguishable from a reported zero — otherwise a trailing usage-less
    // delta overwrites a real output count with 0.
    #[serde(default)]
    usage: Option<AnthropicUsage>,
}

#[derive(Deserialize)]
struct AnthropicMessageDeltaInner {
    stop_reason: Option<String>,
}

/// Resolve a tool call's accumulated `input_json_delta` text into arguments.
///
/// `None` means not runnable — not JSON, or JSON that is not an object (an
/// array, a string, a number, a bool) — and the caller leaves the
/// `__partial_json` sentinel in place so the post-stream sweep fails the turn
/// rather than running the tool on its defaults. `null` is no arguments: `{}`.
///
/// An **empty** accumulator is not malformed. A tool with no parameters has no
/// JSON to stream, and Anthropic still emits an `input_json_delta` carrying
/// `""` — so `from_str("")` failed with "EOF while parsing a value", the
/// sentinel survived, and the sweep rejected the whole turn. Every
/// no-argument tool (`get_status`, `list_files`, …) was uncallable.
fn resolve_tool_arguments(partial: &str) -> Option<serde_json::Value> {
    if partial.trim().is_empty() {
        return Some(serde_json::Value::Object(Default::default()));
    }
    // An object, as every provider requires (`tool_args::parse_tool_arguments`):
    // `null` is no arguments; anything else is not runnable.
    match serde_json::from_str(partial).ok()? {
        serde_json::Value::Null => Some(serde_json::Value::Object(Default::default())),
        v @ serde_json::Value::Object(_) => Some(v),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::traits::ToolDefinition;
    use crate::provider::ModelConfig;

    /// Bedrock's redacted reasoning is opaque here: it is skipped rather
    /// than sent as a `thinking` block with an empty text and signature.
    #[test]
    fn redacted_thinking_from_another_provider_is_not_replayed() {
        let blocks = content_to_anthropic(&[
            Content::thinking_redacted(ApiProtocol::BedrockConverseStream, "AAEC"),
            Content::thinking_signed("t", "s"),
        ]);
        assert_eq!(
            blocks,
            vec![serde_json::json!({"type": "thinking", "thinking": "t", "signature": "s"})]
        );
    }

    fn make_config(cache: CacheConfig) -> StreamConfig {
        StreamConfig {
            model: "claude-sonnet-4-20250514".into(),
            system_prompt: "You are helpful.".into(),
            messages: vec![
                Message::user("Hello"),
                Message::User {
                    content: vec![Content::Text {
                        text: "What is 2+2?".into(),
                    }],
                    timestamp: 0,
                },
            ],
            tools: vec![ToolDefinition {
                name: "bash".into(),
                description: "Run commands".into(),
                parameters: serde_json::json!({"type": "object"}),
            }],
            thinking_level: ThinkingLevel::Off,
            api_key: "test-key".into(),
            max_tokens: Some(1024),
            temperature: None,
            model_config: None,
            cache_config: cache,
            output_schema: None,
        }
    }

    /// A turn of `calls` parallel tool calls: the assistant message and one
    /// result message per call.
    fn tool_turn(turn: usize, calls: usize) -> Vec<Message> {
        let ids: Vec<String> = (0..calls).map(|c| format!("t{turn}c{c}")).collect();
        let mut out = vec![Message::assistant(
            ids.iter()
                .map(|id| Content::ToolCall {
                    id: id.clone(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({ "path": id }),
                    provider_metadata: None,
                })
                .collect(),
            StopReason::ToolUse,
            "claude",
            "anthropic",
            Usage::default(),
        )];
        out.extend(ids.iter().map(|id| Message::ToolResult {
            tool_call_id: id.clone(),
            tool_name: "read_file".into(),
            content: vec![Content::Text { text: "ok".into() }],
            is_error: false,
            timestamp: 0,
        }));
        out
    }

    /// Indices of the messages carrying a `cache_control` breakpoint.
    fn message_breakpoints(body: &serde_json::Value) -> Vec<usize> {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m["content"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|b| b.get("cache_control").is_some()))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn tool_history(calls: usize) -> StreamConfig {
        let mut config = make_config(CacheConfig::default());
        config.messages = vec![Message::user("go")];
        config.messages.extend(tool_turn(0, calls));
        config.messages.extend(tool_turn(1, calls));
        config
    }

    #[test]
    fn a_large_tool_batch_keeps_the_previous_breakpoint_reachable() {
        // Anthropic looks back about 20 blocks from a breakpoint for an
        // earlier cache entry. Twelve parallel calls put the new breakpoint
        // ~24 blocks past the previous request's, so a bridge breakpoint
        // must sit where that request ended: just before the newest
        // assistant message.
        let config = tool_history(12);
        let body = build_request_body(&config, false);
        let msgs = body["messages"].as_array().unwrap();
        let newest_assistant = msgs.iter().rposition(|m| m["role"] == "assistant").unwrap();
        let points = message_breakpoints(&body);
        assert!(
            points.contains(&(newest_assistant - 1)),
            "bridge breakpoint missing: {points:?} (newest assistant at {newest_assistant})"
        );
        assert!(
            points.contains(&(msgs.len() - 2)),
            "main breakpoint: {points:?}"
        );
        // System + last tool + main + bridge: Anthropic's limit is 4.
        let all = body.to_string().matches("cache_control").count();
        assert!(all <= 4, "{all} breakpoints");
    }

    /// The request for `[user, assistant(blocks), user]` with caching on.
    fn body_with_assistant(blocks: Vec<Content>) -> serde_json::Value {
        let mut config = make_config(CacheConfig::default());
        config.messages = vec![
            Message::user("first"),
            Message::assistant(
                blocks,
                StopReason::Refusal,
                "claude",
                "anthropic",
                Usage::default(),
            ),
            Message::user("second"),
        ];
        build_request_body(&config, false)
    }

    /// `(message index, block index, block type)` of every marked block.
    fn marked_blocks(body: &serde_json::Value) -> Vec<(usize, usize, String)> {
        let mut out = Vec::new();
        for (m, message) in body["messages"].as_array().unwrap().iter().enumerate() {
            for (b, block) in message["content"].as_array().unwrap().iter().enumerate() {
                if block.get("cache_control").is_some() {
                    out.push((m, b, block["type"].as_str().unwrap().to_string()));
                }
            }
        }
        out
    }

    #[test]
    fn a_thinking_only_message_takes_no_breakpoint() {
        // Anthropic answers 400 ("thinking.cache_control: Extra inputs are
        // not permitted") for a marker on a thinking block, and the same
        // request is rebuilt every turn, so the session stayed broken. A
        // refused turn that kept only its reasoning is such a message. The
        // breakpoint moves to the message before it.
        for thinking in [
            Content::thinking_signed("reasoning", "sig"),
            Content::thinking_redacted(ApiProtocol::AnthropicMessages, "opaque"),
        ] {
            let body = body_with_assistant(vec![thinking]);
            assert_eq!(
                body["messages"][1]["content"].as_array().unwrap().len(),
                1,
                "the thinking block is still sent"
            );
            assert_eq!(marked_blocks(&body), vec![(0, 0, "text".to_string())]);
        }
    }

    #[test]
    fn a_message_ending_in_thinking_is_marked_on_its_last_other_block() {
        let body = body_with_assistant(vec![
            Content::thinking_signed("before", "sig"),
            Content::Text {
                text: "partial answer".into(),
            },
            Content::thinking_signed("after", "sig"),
            Content::thinking_redacted(ApiProtocol::AnthropicMessages, "opaque"),
        ]);
        assert_eq!(marked_blocks(&body), vec![(1, 1, "text".to_string())]);
    }

    #[test]
    fn only_thinking_in_the_history_leaves_the_messages_unmarked() {
        let mut config = make_config(CacheConfig::default());
        config.messages = vec![
            Message::assistant(
                vec![Content::thinking_signed("reasoning", "sig")],
                StopReason::Stop,
                "claude",
                "anthropic",
                Usage::default(),
            ),
            Message::user("go on"),
        ];
        let body = build_request_body(&config, false);
        assert_eq!(marked_blocks(&body), vec![]);
        // The system prompt and the tools keep theirs.
        assert_eq!(body.to_string().matches("cache_control").count(), 2);
    }

    #[test]
    fn the_bridge_never_lands_on_a_thinking_block() {
        // The bridge goes on the message before the newest assistant message.
        // Make that one end in thinking, with a large batch after it.
        let mut config = tool_history(12);
        let newest_assistant = config
            .messages
            .iter()
            .rposition(|m| matches!(m, Message::Assistant { .. }))
            .unwrap();
        config.messages.insert(
            newest_assistant,
            Message::assistant(
                vec![
                    Content::Text {
                        text: "let me think".into(),
                    },
                    Content::thinking_signed("reasoning", "sig"),
                ],
                StopReason::Stop,
                "claude",
                "anthropic",
                Usage::default(),
            ),
        );
        let body = build_request_body(&config, false);
        let marked = marked_blocks(&body);
        assert!(
            marked.contains(&(newest_assistant, 0, "text".to_string())),
            "bridge on the text block: {marked:?}"
        );
        assert!(marked.iter().all(|(_, _, kind)| kind != "thinking"));

        // Thinking alone: no bridge at all, the main breakpoint stays.
        config.messages[newest_assistant] = Message::assistant(
            vec![Content::thinking_signed("reasoning", "sig")],
            StopReason::Stop,
            "claude",
            "anthropic",
            Usage::default(),
        );
        let body = build_request_body(&config, false);
        let marked = marked_blocks(&body);
        assert_eq!(marked.len(), 1, "{marked:?}");
        assert_eq!(marked[0].0, body["messages"].as_array().unwrap().len() - 2);
    }

    #[test]
    fn only_known_block_types_take_a_breakpoint() {
        for (block, takes) in [
            (serde_json::json!({"type": "text", "text": "hi"}), true),
            (serde_json::json!({"type": "text", "text": ""}), false),
            (serde_json::json!({"type": "image", "source": {}}), true),
            (serde_json::json!({"type": "document", "source": {}}), true),
            (serde_json::json!({"type": "tool_use", "id": "a"}), true),
            (
                serde_json::json!({"type": "tool_result", "tool_use_id": "a"}),
                true,
            ),
            (
                serde_json::json!({"type": "thinking", "thinking": "x"}),
                false,
            ),
            (
                serde_json::json!({"type": "redacted_thinking", "data": "x"}),
                false,
            ),
            (serde_json::json!({"type": "something_new"}), false),
            (serde_json::json!({}), false),
        ] {
            assert_eq!(takes_breakpoint(&block), takes, "{block}");
        }
    }

    #[test]
    fn a_small_tool_batch_needs_no_bridge() {
        let body = build_request_body(&tool_history(2), false);
        assert_eq!(message_breakpoints(&body).len(), 1);
    }

    #[test]
    fn test_cache_auto_places_all_breakpoints() {
        let body = build_request_body(&make_config(CacheConfig::default()), false);

        // System prompt should have cache_control
        let system = &body["system"][0];
        assert_eq!(system["cache_control"]["type"], "ephemeral");

        // Last tool should have cache_control
        let tools = body["tools"].as_array().unwrap();
        let last_tool = tools.last().unwrap();
        assert_eq!(last_tool["cache_control"]["type"], "ephemeral");

        // Second-to-last message should have cache_control
        let msgs = body["messages"].as_array().unwrap();
        let second_to_last = &msgs[msgs.len() - 2];
        let content = second_to_last["content"].as_array().unwrap();
        let last_block = content.last().unwrap();
        assert_eq!(last_block["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn test_cache_disabled_no_breakpoints() {
        let config = CacheConfig {
            enabled: false,
            strategy: CacheStrategy::Auto,
            ..CacheConfig::default()
        };
        let body = build_request_body(&make_config(config), false);

        // System prompt should NOT have cache_control
        let system = &body["system"][0];
        assert!(system.get("cache_control").is_none());

        // Tools should NOT have cache_control
        let tools = body["tools"].as_array().unwrap();
        assert!(tools.last().unwrap().get("cache_control").is_none());

        // Messages should NOT have cache_control on any block
        let msgs = body["messages"].as_array().unwrap();
        for msg in msgs {
            if let Some(content) = msg["content"].as_array() {
                for block in content {
                    assert!(block.get("cache_control").is_none());
                }
            }
        }
    }

    #[test]
    fn test_cache_manual_system_only() {
        let config = CacheConfig {
            enabled: true,
            strategy: CacheStrategy::Manual {
                cache_system: true,
                cache_tools: false,
                cache_messages: false,
            },
            ..CacheConfig::default()
        };
        let body = build_request_body(&make_config(config), false);

        // System: cached
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        // Tools: not cached
        assert!(body["tools"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .get("cache_control")
            .is_none());
        // Messages: not cached
        let msgs = body["messages"].as_array().unwrap();
        let second = &msgs[msgs.len() - 2];
        let content = second["content"].as_array().unwrap();
        assert!(content.last().unwrap().get("cache_control").is_none());
    }

    #[test]
    fn test_usage_cache_hit_rate() {
        let usage = Usage {
            input: 100,
            output: 50,
            cache_read: 900,
            cache_write: 0,
            total_tokens: 1050,
        };
        let rate = usage.cache_hit_rate();
        assert!((rate - 0.9).abs() < 0.001); // 900 / (100 + 900 + 0) = 0.9

        let empty = Usage::default();
        assert_eq!(empty.cache_hit_rate(), 0.0);
    }

    #[test]
    fn structured_output_disables_thinking() {
        // Forced tool_choice + extended thinking is an API-level conflict:
        // the schema wins and no thinking field may be emitted.
        let mut config = make_config(CacheConfig::default());
        config.thinking_level = ThinkingLevel::High;
        config.output_schema = Some(crate::provider::OutputSchema::new(
            "structured_output",
            serde_json::json!({"type": "object"}),
        ));
        let body = build_request_body(&config, false);
        assert!(body["thinking"].is_null(), "thinking must be skipped");
        assert!(body["output_config"].is_null());
        assert_eq!(body["tool_choice"]["name"], "structured_output");
    }

    #[test]
    fn test_structured_output_forces_synthetic_tool() {
        let mut config = make_config(CacheConfig::default());
        config.output_schema = Some(crate::provider::OutputSchema::new(
            "structured_output",
            serde_json::json!({"type": "object", "properties": {"answer": {"type": "string"}}}),
        ));
        let body = build_request_body(&config, false);

        let tools = body["tools"].as_array().unwrap();
        let synthetic = tools.last().unwrap();
        assert_eq!(synthetic["name"], "structured_output");
        assert_eq!(
            synthetic["input_schema"]["properties"]["answer"]["type"],
            "string"
        );
        assert_eq!(body["tool_choice"]["type"], "tool");
        assert_eq!(body["tool_choice"]["name"], "structured_output");
    }

    fn structured_schema() -> crate::provider::OutputSchema {
        crate::provider::OutputSchema::new(
            "structured_output",
            serde_json::json!({
                "type": "object",
                "properties": {"answer": {"type": "string"}},
                "required": ["answer"],
                "additionalProperties": false,
            }),
        )
    }

    /// A config on `mc` (model id taken from it) with a structured schema.
    fn structured_config(mc: ModelConfig, level: ThinkingLevel) -> StreamConfig {
        let mut config = make_config(CacheConfig::default());
        config.model = mc.id.clone();
        config.model_config = Some(mc);
        config.thinking_level = level;
        config.output_schema = Some(structured_schema());
        config
    }

    /// The whole tool-forced request, pinned. With the flag off (the default,
    /// and what every config persisted before the flag deserializes to) the
    /// body is exactly what it was before `native_structured_output` existed:
    /// synthetic tool appended, tool forced, thinking dropped, no
    /// `output_config`.
    #[test]
    fn tool_forced_structured_body_is_unchanged() {
        let expected = serde_json::json!({
            "model": "claude-fable-5",
            "max_tokens": 1024,
            "stream": true,
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "Hello", "cache_control": {"type": "ephemeral"}},
                ]},
                {"role": "user", "content": [{"type": "text", "text": "What is 2+2?"}]},
            ],
            "system": [
                {"type": "text", "text": "You are helpful.", "cache_control": {"type": "ephemeral"}},
            ],
            "tools": [
                {
                    "name": "bash",
                    "description": "Run commands",
                    "input_schema": {"type": "object"},
                    "cache_control": {"type": "ephemeral"},
                },
                {
                    "name": "structured_output",
                    "description": "Produce the final answer in the required schema.",
                    "input_schema": structured_schema().schema,
                },
            ],
            "tool_choice": {"type": "tool", "name": "structured_output"},
        });
        let mut no_compat = ModelConfig::claude_fable_5();
        no_compat.anthropic = None;
        let mut flag_off = ModelConfig::claude_fable_5();
        flag_off.anthropic = Some(crate::provider::AnthropicCompat::default());
        for mc in [no_compat, flag_off] {
            let body = build_request_body(&structured_config(mc, ThinkingLevel::High), false);
            assert_eq!(body, expected);
            assert_eq!(
                serde_json::to_string(&body).unwrap(),
                serde_json::to_string(&expected).unwrap()
            );
        }
    }

    /// #175: Fable 5.1 and Opus 5.5 reject forced `tool_choice`, so their
    /// presets constrain the reply natively: `output_config.format`, no
    /// synthetic tool, no `tool_choice`, user tools left alone.
    #[test]
    fn native_structured_output_sends_output_config_format() {
        for mc in [
            ModelConfig::claude_fable_5_1(),
            ModelConfig::claude_opus_5_5(),
        ] {
            let id = mc.id.clone();
            let body = build_request_body(&structured_config(mc, ThinkingLevel::Off), false);
            assert_eq!(
                body["output_config"],
                serde_json::json!({
                    "format": {"type": "json_schema", "schema": structured_schema().schema},
                }),
                "{id}"
            );
            assert!(body.get("tool_choice").is_none(), "{id}: {body}");
            let tools = body["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 1, "{id}: only the user's tool");
            assert_eq!(tools[0]["name"], "bash");
            // Off omits the field (never `disabled`, which both reject).
            assert!(body.get("thinking").is_none(), "{id}");
        }
    }

    /// Near miss for #175: the same model and schema, differing only in the
    /// flag. Off forces the tool; on sends the format. Nothing else moves.
    #[test]
    fn native_flag_is_the_only_switch() {
        let native = ModelConfig::claude_fable_5_1();
        let mut forced = ModelConfig::claude_fable_5_1();
        forced.anthropic.as_mut().unwrap().native_structured_output = false;

        let n = build_request_body(&structured_config(native, ThinkingLevel::Off), false);
        let f = build_request_body(&structured_config(forced, ThinkingLevel::Off), false);
        assert_eq!(f["tool_choice"]["name"], "structured_output");
        assert_eq!(f["tools"].as_array().unwrap().len(), 2);
        assert!(f.get("output_config").is_none());
        assert!(n.get("tool_choice").is_none());
        assert_eq!(n["tools"].as_array().unwrap().len(), 1);

        let strip = |mut v: serde_json::Value| {
            let o = v.as_object_mut().unwrap();
            o.remove("tools");
            o.remove("tool_choice");
            o.remove("output_config");
            v
        };
        assert_eq!(strip(n), strip(f));
    }

    /// The native path forces no tool, so thinking is not dropped, and the
    /// effort must share `output_config` with the format rather than
    /// overwrite it.
    #[test]
    fn native_structured_output_merges_with_effort() {
        for (level, effort) in [
            (ThinkingLevel::Low, "low"),
            (ThinkingLevel::High, "high"),
            (ThinkingLevel::Max, "max"),
        ] {
            let body = build_request_body(
                &structured_config(ModelConfig::claude_opus_5_5(), level),
                false,
            );
            assert_eq!(body["thinking"], serde_json::json!({"type": "adaptive"}));
            assert_eq!(
                body["output_config"],
                serde_json::json!({
                    "effort": effort,
                    "format": {"type": "json_schema", "schema": structured_schema().schema},
                })
            );
            assert!(body.get("tool_choice").is_none());
        }
    }

    /// Legacy budget thinking has no `effort`; the format stands alone and
    /// the budget is still sent.
    #[test]
    fn native_structured_output_with_legacy_thinking() {
        let mut mc = ModelConfig::anthropic("claude-opus-4-5", "Claude Opus 4.5");
        mc.anthropic =
            Some(crate::provider::AnthropicCompat::legacy().with_native_structured_output(true));
        let body = build_request_body(&structured_config(mc, ThinkingLevel::Medium), false);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(
            body["thinking"]["budget_tokens"],
            legacy_thinking_budget(ThinkingLevel::Medium)
        );
        assert_eq!(
            body["output_config"],
            serde_json::json!({
                "format": {"type": "json_schema", "schema": structured_schema().schema},
            })
        );
    }

    /// Haiku 4.5 supports only budget thinking (`type: "adaptive"` is a 400),
    /// so its preset sends `enabled` + `budget_tokens` even alongside the
    /// native format — and `output_config` carries no `effort`.
    #[test]
    fn haiku_4_5_structured_with_thinking_uses_budget() {
        let body = build_request_body(
            &structured_config(ModelConfig::claude_haiku_4_5(), ThinkingLevel::Medium),
            false,
        );
        assert_eq!(body["thinking"]["type"], "enabled", "{body}");
        assert_eq!(
            body["thinking"]["budget_tokens"],
            legacy_thinking_budget(ThinkingLevel::Medium)
        );
        assert_eq!(
            body["output_config"],
            serde_json::json!({
                "format": {"type": "json_schema", "schema": structured_schema().schema},
            })
        );
        assert!(body.get("tool_choice").is_none());

        // Without a schema, too: never adaptive on Haiku 4.5.
        let mut plain = structured_config(ModelConfig::claude_haiku_4_5(), ThinkingLevel::High);
        plain.output_schema = None;
        let body = build_request_body(&plain, false);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert!(body.get("output_config").is_none(), "{body}");
    }

    #[test]
    fn test_tool_result_with_image() {
        let config = StreamConfig {
            model: "claude-sonnet-4-20250514".into(),
            system_prompt: "".into(),
            messages: vec![
                Message::Assistant {
                    content: vec![Content::ToolCall {
                        provider_metadata: None,
                        id: "tc-1".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "test.png"}),
                    }],
                    stop_reason: StopReason::ToolUse,
                    model: "test".into(),
                    provider: "test".into(),
                    usage: Usage::default(),
                    timestamp: 0,
                    error_message: None,
                },
                Message::ToolResult {
                    tool_call_id: "tc-1".into(),
                    tool_name: "read_file".into(),
                    content: vec![
                        Content::Text {
                            text: "screenshot".into(),
                        },
                        Content::Image {
                            data: "aW1hZ2VkYXRh".into(),
                            mime_type: "image/png".into(),
                        },
                    ],
                    is_error: false,
                    timestamp: 0,
                },
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test-key".into(),
            max_tokens: Some(1024),
            temperature: None,
            model_config: None,
            cache_config: CacheConfig {
                enabled: false,
                strategy: CacheStrategy::Disabled,
                ..CacheConfig::default()
            },
            output_schema: None,
        };

        let body = build_request_body(&config, false);
        let msgs = body["messages"].as_array().unwrap();
        // The ToolResult message (second message)
        let tool_msg = &msgs[1];
        let tool_result = &tool_msg["content"][0];
        assert_eq!(tool_result["type"], "tool_result");
        // content should be an array (not a string) since it has images
        let content = tool_result["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
    }

    #[test]
    fn test_tool_result_text_only_uses_string() {
        let config = StreamConfig {
            model: "claude-sonnet-4-20250514".into(),
            system_prompt: "".into(),
            messages: vec![
                Message::Assistant {
                    content: vec![Content::ToolCall {
                        provider_metadata: None,
                        id: "tc-1".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command": "echo hi"}),
                    }],
                    stop_reason: StopReason::ToolUse,
                    model: "test".into(),
                    provider: "test".into(),
                    usage: Usage::default(),
                    timestamp: 0,
                    error_message: None,
                },
                Message::ToolResult {
                    tool_call_id: "tc-1".into(),
                    tool_name: "bash".into(),
                    content: vec![Content::Text {
                        text: "hello".into(),
                    }],
                    is_error: false,
                    timestamp: 0,
                },
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test-key".into(),
            max_tokens: Some(1024),
            temperature: None,
            model_config: None,
            cache_config: CacheConfig {
                enabled: false,
                strategy: CacheStrategy::Disabled,
                ..CacheConfig::default()
            },
            output_schema: None,
        };

        let body = build_request_body(&config, false);
        let msgs = body["messages"].as_array().unwrap();
        let tool_result = &msgs[1]["content"][0];
        // Text-only: content should be a plain string
        assert_eq!(tool_result["content"], "hello");
    }

    #[test]
    fn test_tool_result_sends_every_text_block() {
        // An MCP server may answer in several text blocks (ESLint's: an intro,
        // the findings, a closing note); the model must see all of them.
        let config = StreamConfig {
            model: "claude-sonnet-4-20250514".into(),
            system_prompt: "".into(),
            messages: vec![Message::ToolResult {
                tool_call_id: "tc-1".into(),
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
            api_key: "test-key".into(),
            max_tokens: Some(1024),
            temperature: None,
            model_config: None,
            cache_config: CacheConfig {
                enabled: false,
                strategy: CacheStrategy::Disabled,
                ..CacheConfig::default()
            },
            output_schema: None,
        };

        let body = build_request_body(&config, false);
        let tool_result = &body["messages"][0]["content"][0];
        assert_eq!(tool_result["type"], "tool_result");
        assert_eq!(
            tool_result["content"],
            "Here are the results:\n[{\"line\":3}]"
        );
    }
    #[test]
    fn test_content_to_anthropic_filters_empty_text() {
        let content = vec![
            Content::Text { text: "".into() },
            Content::Text {
                text: "hello".into(),
            },
            Content::Text { text: "".into() },
        ];
        let result = content_to_anthropic(&content);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0]["text"], "hello");
    }

    #[test]
    fn test_cache_control_not_set_on_empty_text_block() {
        let config = StreamConfig {
            model: "claude-sonnet-4-20250514".into(),
            system_prompt: "You are helpful.".into(),
            messages: vec![
                Message::User {
                    content: vec![Content::Text {
                        text: "first message".into(),
                    }],
                    timestamp: 0,
                },
                Message::User {
                    content: vec![Content::Text { text: "".into() }],
                    timestamp: 0,
                },
                Message::User {
                    content: vec![Content::Text {
                        text: "last".into(),
                    }],
                    timestamp: 0,
                },
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test-key".into(),
            max_tokens: Some(1024),
            temperature: None,
            model_config: None,
            cache_config: CacheConfig::default(),
            output_schema: None,
        };
        let body = build_request_body(&config, false);
        let msgs = body["messages"].as_array().unwrap();
        // The second-to-last message has only an empty text block which gets filtered,
        // so its content array should be empty
        let second_to_last = &msgs[msgs.len() - 2];
        let content = second_to_last["content"].as_array().unwrap();
        assert!(
            content.is_empty(),
            "empty text blocks should be filtered out"
        );

        // Cache breakpoint should fall back to the first message instead
        let first = &msgs[0];
        let first_content = first["content"].as_array().unwrap();
        let last_block = first_content.last().unwrap();
        assert_eq!(
            last_block["cache_control"]["type"], "ephemeral",
            "cache_control should fall back to an earlier message with content"
        );
    }

    #[test]
    fn test_cache_breakpoint_falls_back_when_second_to_last_is_empty() {
        // When the second-to-last message has only empty text blocks, the cache
        // breakpoint should scan backwards and land on an earlier non-empty message.
        let config = StreamConfig {
            model: "claude-sonnet-4-20250514".into(),
            system_prompt: "You are helpful.".into(),
            messages: vec![
                Message::User {
                    content: vec![Content::Text {
                        text: "first message".into(),
                    }],
                    timestamp: 0,
                },
                Message::User {
                    content: vec![Content::Text { text: "".into() }],
                    timestamp: 0,
                },
                Message::User {
                    content: vec![Content::Text {
                        text: "last message".into(),
                    }],
                    timestamp: 0,
                },
            ],
            tools: vec![],
            thinking_level: ThinkingLevel::Off,
            api_key: "test-key".into(),
            max_tokens: Some(1024),
            temperature: None,
            model_config: None,
            cache_config: CacheConfig::default(),
            output_schema: None,
        };

        let body = build_request_body(&config, false);
        let msgs = body["messages"].as_array().unwrap();

        // cache_control should be placed on the first message (fallback)
        let first_content = msgs[0]["content"].as_array().unwrap();
        assert_eq!(
            first_content.last().unwrap()["cache_control"]["type"],
            "ephemeral"
        );
    }

    #[test]
    fn test_adaptive_thinking_by_default() {
        let mut config = make_config(CacheConfig::default());
        config.thinking_level = ThinkingLevel::High;

        let body = build_request_body(&config, false);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert!(body["thinking"].get("budget_tokens").is_none());
        assert_eq!(body["output_config"]["effort"], "high");
    }

    #[test]
    fn test_adaptive_thinking_effort_mapping() {
        for (level, effort) in [
            (ThinkingLevel::Minimal, "low"),
            (ThinkingLevel::Low, "low"),
            (ThinkingLevel::Medium, "medium"),
            (ThinkingLevel::High, "high"),
            (ThinkingLevel::XHigh, "xhigh"),
            (ThinkingLevel::Max, "max"),
        ] {
            let mut config = make_config(CacheConfig::default());
            config.thinking_level = level;
            let body = build_request_body(&config, false);
            assert_eq!(body["output_config"]["effort"], effort);
        }
    }

    #[test]
    fn test_adaptive_thinking_xhigh_and_max_pass_through() {
        // Anthropic's effort ladder is low/medium/high/xhigh/max; the two top
        // rungs were unreachable before XHigh/Max existed (#171). `make_config`
        // has no `model_config`, hence no compat: every level is sent as
        // asked, whatever the model id (#498 clamps only by the compat flags).
        for (level, effort) in [(ThinkingLevel::XHigh, "xhigh"), (ThinkingLevel::Max, "max")] {
            let mut config = make_config(CacheConfig::default());
            config.thinking_level = level;
            let body = build_request_body(&config, false);
            assert_eq!(body["thinking"]["type"], "adaptive");
            assert_eq!(body["output_config"]["effort"], effort);
        }
    }

    /// #498: Opus 4.6 / Sonnet 4.6 take `max` but not `xhigh`, so a config
    /// built from such an id sends `XHigh` as `high` instead of a level the
    /// model rejects; 4.7 and later get the level asked for.
    #[test]
    fn an_effort_level_the_model_lacks_is_sent_one_lower() {
        use crate::provider::ModelConfig;
        for (mc, level, effort) in [
            (
                ModelConfig::claude_sonnet_4_6(),
                ThinkingLevel::XHigh,
                "high",
            ),
            (ModelConfig::claude_sonnet_4_6(), ThinkingLevel::Max, "max"),
            (
                ModelConfig::anthropic("claude-opus-4-6", "Opus 4.6"),
                ThinkingLevel::XHigh,
                "high",
            ),
            (
                ModelConfig::anthropic("claude-opus-4-7", "Opus 4.7"),
                ThinkingLevel::XHigh,
                "xhigh",
            ),
            (
                ModelConfig::claude_opus_5_5(),
                ThinkingLevel::XHigh,
                "xhigh",
            ),
            (ModelConfig::claude_opus_5_5(), ThinkingLevel::Max, "max"),
            (
                ModelConfig::anthropic("claude-mythos-preview-20260407", "Mythos Preview"),
                ThinkingLevel::XHigh,
                "high",
            ),
            // Flags set by hand: `xhigh` without `max`.
            (
                {
                    let mut mc = ModelConfig::anthropic("gateway-model", "Gateway");
                    mc.anthropic =
                        Some(crate::provider::AnthropicCompat::default().with_max_effort(false));
                    mc
                },
                ThinkingLevel::Max,
                "xhigh",
            ),
        ] {
            let mut config = make_config(CacheConfig::default());
            config.model = mc.id.clone();
            config.thinking_level = level;
            config.model_config = Some(mc);
            let body = build_request_body(&config, false);
            assert_eq!(body["thinking"]["type"], "adaptive", "{}", config.model);
            assert_eq!(body["output_config"]["effort"], effort, "{}", config.model);
        }
    }

    #[test]
    fn test_legacy_thinking_budget_for_xhigh_and_max() {
        let mut mc = crate::provider::ModelConfig::anthropic("claude-opus-4-1", "Opus 4.1");
        mc.anthropic = Some(crate::provider::AnthropicCompat::legacy());
        for (level, budget) in [
            (ThinkingLevel::High, 8192),
            (ThinkingLevel::XHigh, 16_384),
            (ThinkingLevel::Max, 30_720),
        ] {
            let mut config = make_config(CacheConfig::default());
            config.thinking_level = level;
            config.max_tokens = Some(1024);
            config.model_config = Some(mc.clone());
            let body = build_request_body(&config, false);
            assert_eq!(body["thinking"]["budget_tokens"], budget);
            // Budget thinking carries no effort, at any level.
            assert!(body.get("output_config").is_none(), "{level:?}");
            // Raised above the budget, and still inside Opus 4/4.1's 32,000
            // output ceiling (the smallest among budget-thinking models).
            let max_tokens = body["max_tokens"].as_u64().unwrap();
            assert!(max_tokens > budget && max_tokens <= 32_000);
        }
    }

    #[test]
    fn test_legacy_thinking_budget_clamped_to_api_minimum() {
        let mut config = make_config(CacheConfig::default());
        config.thinking_level = ThinkingLevel::Minimal;
        let mut mc = crate::provider::ModelConfig::anthropic("claude-sonnet-4-5", "Sonnet 4.5");
        mc.anthropic = Some(crate::provider::AnthropicCompat::legacy());
        config.model_config = Some(mc);

        let body = build_request_body(&config, false);
        assert_eq!(body["thinking"]["type"], "enabled");
        // API minimum is 1024
        assert_eq!(body["thinking"]["budget_tokens"], 1024);
        // max_tokens must exceed budget_tokens even though the request asked for 1024
        assert!(body["max_tokens"].as_u64().unwrap() > 1024);
    }

    #[test]
    fn test_thinking_off_sends_no_thinking_field() {
        let config = make_config(CacheConfig::default());
        let body = build_request_body(&config, false);
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn test_max_tokens_falls_back_to_model_config() {
        let mut config = make_config(CacheConfig::default());
        config.max_tokens = None;
        // An id the price table gives no limits: the generic 16,000.
        config.model_config = Some(crate::provider::ModelConfig::anthropic(
            "claude-unlisted-9",
            "Unlisted",
        ));

        let body = build_request_body(&config, false);
        assert_eq!(body["max_tokens"], 16_000);
    }

    #[test]
    fn test_explicit_max_tokens_beats_model_config() {
        let mut config = make_config(CacheConfig::default());
        config.max_tokens = Some(1024);
        config.model_config = Some(crate::provider::ModelConfig::claude_sonnet_5());

        let body = build_request_body(&config, false);
        assert_eq!(body["max_tokens"], 1024);
    }

    #[test]
    fn test_adaptive_thinking_does_not_clamp_max_tokens() {
        let mut config = make_config(CacheConfig::default());
        config.thinking_level = ThinkingLevel::High;
        config.max_tokens = Some(1024);

        let body = build_request_body(&config, false);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["max_tokens"], 1024);
    }

    #[test]
    fn test_empty_assistant_message_is_skipped() {
        let mut config = make_config(CacheConfig::default());
        // A refused turn leaves an assistant message with no serializable content.
        config.messages = vec![
            Message::user("Hello"),
            Message::Assistant {
                content: vec![],
                stop_reason: StopReason::Refusal,
                model: "claude-sonnet-5".into(),
                provider: "anthropic".into(),
                usage: Usage::default(),
                timestamp: 0,
                error_message: Some("refused".into()),
            },
            Message::user("Try again"),
        ];

        let body = build_request_body(&config, false);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "empty assistant message must be dropped");
        assert!(msgs.iter().all(|m| m["role"] == "user"));
    }

    #[test]
    fn test_legacy_official_base_url_without_version_still_works() {
        // Configs persisted before 0.9.0 carry the un-versioned host.
        let mut config = make_config(CacheConfig::default());
        let mut mc = crate::provider::ModelConfig::anthropic("claude-sonnet-5", "Claude Sonnet 5");
        mc.base_url = "https://api.anthropic.com".into();
        config.model_config = Some(mc);
        assert_eq!(
            request_url(&config),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn test_request_url_from_model_config_base_url() {
        let mut config = make_config(CacheConfig::default());
        assert_eq!(
            request_url(&config),
            "https://api.anthropic.com/v1/messages"
        );

        let mut mc = crate::provider::ModelConfig::anthropic("claude-sonnet-5", "Claude Sonnet 5");
        mc.base_url = "https://opencode.ai/zen/v1".into();
        config.model_config = Some(mc.clone());
        assert_eq!(request_url(&config), "https://opencode.ai/zen/v1/messages");

        // trailing slash is tolerated
        mc.base_url = "https://opencode.ai/zen/v1/".into();
        config.model_config = Some(mc);
        assert_eq!(request_url(&config), "https://opencode.ai/zen/v1/messages");
    }

    #[test]
    fn test_default_base_url_yields_official_endpoint() {
        let mut config = make_config(CacheConfig::default());
        config.model_config = Some(crate::provider::ModelConfig::anthropic(
            "claude-opus-4-8",
            "Claude Opus 4.8",
        ));
        assert_eq!(
            request_url(&config),
            "https://api.anthropic.com/v1/messages"
        );
    }
}

#[cfg(test)]
mod no_arg_tool_calls {
    use super::resolve_tool_arguments;

    /// A tool with no parameters must be callable.
    ///
    /// Found by the live release smoke, not by the suite: `MockProvider` never
    /// streams SSE, so nothing exercised the `input_json_delta` accumulator.
    /// Anthropic answered a `read_log` call with an empty argument stream and
    /// the whole turn failed with "tool call(s) with unusable arguments".
    #[test]
    fn an_empty_argument_stream_is_an_empty_object() {
        for partial in ["", "   ", "\n"] {
            assert_eq!(
                resolve_tool_arguments(partial),
                Some(serde_json::json!({})),
                "a no-parameter tool streams no JSON; {partial:?} must resolve to {{}}"
            );
        }
    }

    /// A tool's input is an object. `null` is read as no arguments, as every
    /// other provider reads it; any other non-object (an array, a string —
    /// e.g. double-encoded) is not runnable, like malformed JSON.
    #[test]
    fn arguments_that_are_not_an_object_are_not_runnable() {
        assert_eq!(resolve_tool_arguments("null"), Some(serde_json::json!({})));
        for partial in ["[1]", r#""{\"path\":\"/\"}""#, "42", "true"] {
            assert_eq!(resolve_tool_arguments(partial), None, "{partial}");
        }
    }

    #[test]
    fn well_formed_arguments_parse() {
        assert_eq!(
            resolve_tool_arguments(r#"{"service":"api"}"#),
            Some(serde_json::json!({"service": "api"}))
        );
    }

    /// Genuinely malformed input must still fail, or a truncated stream would
    /// silently run the tool on its defaults — the case the sentinel exists for.
    #[test]
    fn malformed_arguments_still_fail() {
        for partial in [r#"{"service":"#, "not json", "{"] {
            assert_eq!(
                resolve_tool_arguments(partial),
                None,
                "{partial:?} is truncated or invalid and must not resolve"
            );
        }
    }
}

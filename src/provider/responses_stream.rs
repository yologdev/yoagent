//! Shared SSE parser for the OpenAI Responses event stream, used by both
//! [`OpenAiResponsesProvider`](super::OpenAiResponsesProvider) and
//! [`AzureOpenAiProvider`](super::AzureOpenAiProvider) (Azure serves the same
//! Responses API with the same event names).
//!
//! Event names and payload shapes follow OpenAI's generated types
//! (`openai-python`, `src/openai/types/responses/response_*_event.py`):
//!
//! - A function call **starts** with `response.output_item.added` whose
//!   `item.type == "function_call"` (carrying `call_id`, `name`, `id`). There
//!   is no `response.function_call_arguments.start` event.
//! - `response.function_call_arguments.delta` carries `output_index` and
//!   `item_id`, so parallel calls are routed to their own buffer rather than
//!   to "the last one".
//! - `response.function_call_arguments.done` and `response.output_item.done`
//!   carry the complete `arguments`; they are the source of truth, which also
//!   covers servers that send no deltas at all.
//! - Reasoning arrives as `response.reasoning_summary_text.delta` (summaries,
//!   what hosted OpenAI reasoning models stream) and
//!   `response.reasoning_text.delta` (raw reasoning content).
//! - The finished reasoning item arrives in `response.output_item.done`
//!   (`item.type == "reasoning"`, with `id`, `summary` and, when requested,
//!   `encrypted_content`; the copy in `output_item.added` "may be
//!   incomplete"). An item carrying `encrypted_content` is kept on its
//!   thinking block as redacted data for the stream's protocol (a JSON object
//!   `{id, summary, encrypted_content}`), so the next request can replay it
//!   in place; see `responses_request.rs`. A summary sent only in the
//!   finished item becomes the block's text. With whole-item replay
//!   (`OpenAiCompat::replays_reasoning_items`) the whole item object is kept
//!   instead, with or without `encrypted_content`, under [`ORIGIN_KEY`].
//! - A replayed reasoning item must be followed by its paired output item
//!   ("Item 'rs_…' of type 'reasoning' was provided without its required
//!   following item"), so the ids of the output items that followed it in
//!   the response (up to the next reasoning item, stored or not) are kept in
//!   the same stored JSON: `call_ids` maps each
//!   `function_call`'s `call_id` to its item `id` (`fc_…`), and `message_id`
//!   is the id (`msg_…`) of the first `message` after it. They ride on the
//!   reasoning item, so they carry its protocol tag and are replayed only
//!   where it is (`Content::ToolCall::provider_metadata` stays Gemini's).
//! - `response.completed` / `response.incomplete` carry the final `usage`,
//!   including `input_tokens_details.cached_tokens` and `.cache_write_tokens`.
//!   A usage count sent as explicit `null` reads as 0 rather than failing the
//!   whole terminal event (which would drop the usage and the stop reason).
//! - A refusal streams as `response.refusal.delta` / `response.refusal.done`
//!   (`ResponseRefusalDeltaEvent` / `ResponseRefusalDoneEvent`), and appears as
//!   a `{"type": "refusal", "refusal": …}` content part
//!   (`ResponseOutputRefusal`) in `response.content_part.done` and in the
//!   finished `message` item. It becomes [`StopReason::Refusal`], its text is
//!   kept as the turn's text, and [`error_message`](ResponsesStreamState::error_message)
//!   explains it — the same shape as the Anthropic and Gemini refusals.
//! - `incomplete_details.reason` (`Response.IncompleteDetails`) is one of
//!   `max_output_tokens`, `max_messages`, `content_filter`, `steered`.
//!   `content_filter` is a [`StopReason::Refusal`]; every other reason stays
//!   [`StopReason::Length`].

use super::model::ApiProtocol;
use super::openai_compat::null_as_zero;
use super::tool_args::finalize_tool_arguments;
use super::traits::{classify_sse_error_event_redacted, ProviderError, Redactor, StreamEvent};
use crate::types::{Content, StopReason, Usage};
use serde::Deserialize;
use std::collections::HashMap;
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// Key, in a stored reasoning item, of the `call_id` → item `id` map of the
/// function calls that followed it.
pub(crate) const CALL_IDS_KEY: &str = "call_ids";

/// Key, in a stored reasoning item, of the id of the first `message` item
/// that followed it.
pub(crate) const MESSAGE_ID_KEY: &str = "message_id";
/// Key, in a reasoning item stored whole
/// (`OpenAiCompat::replays_reasoning_items`), of where it came from
/// (`responses_request::reasoning_origin`): it is replayed only there. Its
/// presence is what tells a whole item from this crate's
/// `{id, summary, encrypted_content}` form.
pub(crate) const ORIGIN_KEY: &str = "yoagent_origin";

/// What the caller's read loop should do after an event.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Flow {
    Continue,
    /// A terminal event (`response.completed` / `response.incomplete`) arrived.
    Done,
}

/// One in-flight function call. Its `Content::ToolCall` slot is reserved in
/// `content` when the call starts, so content order follows `output_index`.
struct CallSlot {
    content_index: usize,
    output_index: Option<usize>,
    item_id: Option<String>,
    call_id: String,
    name: String,
    arguments: String,
    ended: bool,
}

/// Which kind of reasoning text a thinking block collects. Summaries and raw
/// reasoning text for the same item go to separate blocks.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ReasoningKind {
    Summary,
    Text,
}

/// Accumulates a Responses stream into assistant content, usage and a stop
/// reason. Feed it every SSE message with [`handle`](Self::handle), then call
/// [`finish`](Self::finish).
pub(crate) struct ResponsesStreamState {
    label: &'static str,
    redactor: Redactor,
    /// The API this stream came from; tags the reasoning items it stores.
    protocol: ApiProtocol,
    content: Vec<Content>,
    /// output_index (None when a server omits it) → content index of its text block.
    text_slots: HashMap<Option<usize>, usize>,
    /// (output_index, kind) → (content index, last part index seen).
    thinking_slots: HashMap<(Option<usize>, ReasoningKind), (usize, Option<u64>)>,
    calls: Vec<CallSlot>,
    /// Content indices of the thinking blocks that store a reasoning item, in
    /// content order.
    reasoning_blocks: Vec<usize>,
    /// Where every finished reasoning item starts in content order, stored or
    /// not: its thinking block's index, or, for one with no block, the index
    /// the next item takes. Output items after it belong to it, not to an
    /// earlier stored reasoning item. Paired with the item's output_index.
    reasoning_bounds: Vec<(usize, Option<usize>)>,
    /// output_index → the `message` item id sent for it.
    message_ids: HashMap<Option<usize>, String>,
    usage: Usage,
    /// Whether a terminal event carried a readable `usage`.
    usage_seen: bool,
    stop_reason: StopReason,
    /// output_index → the refusal text received for it so far. Present once
    /// any refusal signal arrived for that output item.
    refusals: HashMap<Option<usize>, String>,
    /// Why the response was stopped by a content filter, when it was.
    filtered: Option<String>,
    /// `Some` when reasoning items are kept whole for replay
    /// (`OpenAiCompat::replays_reasoning_items`): where they come from,
    /// recorded in each under [`ORIGIN_KEY`].
    replay_origin: Option<String>,
}

impl ResponsesStreamState {
    /// [`for_request`](Self::for_request) with no secrets to replace and
    /// without whole-item replay (tests).
    #[cfg(test)]
    pub(crate) fn new(label: &'static str, protocol: ApiProtocol) -> Self {
        Self::for_request(label, protocol, Redactor::default(), None)
    }

    /// [`for_request`](Self::for_request) with no secrets to replace
    /// (tests).
    #[cfg(test)]
    pub(crate) fn new_with_reasoning_replay(
        label: &'static str,
        protocol: ApiProtocol,
        replay_origin: Option<String>,
    ) -> Self {
        Self::for_request(label, protocol, Redactor::default(), replay_origin)
    }

    /// `label` names the provider in log lines; `protocol` is the API the
    /// stream came from, recorded on the reasoning items it stores;
    /// `redactor` holds the request's secrets, replaced in what the stream
    /// logs and in the errors it returns; `replay_origin`
    /// (`responses_request::reasoning_origin`) is `Some` to keep reasoning
    /// items whole.
    pub(crate) fn for_request(
        label: &'static str,
        protocol: ApiProtocol,
        redactor: Redactor,
        replay_origin: Option<String>,
    ) -> Self {
        Self {
            label,
            redactor,
            protocol,
            content: Vec::new(),
            text_slots: HashMap::new(),
            thinking_slots: HashMap::new(),
            calls: Vec::new(),
            reasoning_blocks: Vec::new(),
            reasoning_bounds: Vec::new(),
            message_ids: HashMap::new(),
            usage: Usage::default(),
            usage_seen: false,
            stop_reason: StopReason::Stop,
            refusals: HashMap::new(),
            filtered: None,
            replay_origin,
        }
    }

    /// The explanation to put on the assistant message's `error_message`:
    /// set for a refusal or a content-filter stop, `None` otherwise. Read it
    /// before [`finish`](Self::finish), which consumes the state.
    pub(crate) fn error_message(&self) -> Option<String> {
        if let Some(reason) = &self.filtered {
            return Some(format!(
                "Response stopped by the content filter (incomplete_details.reason: {reason})"
            ));
        }
        if self.refusals.is_empty() {
            return None;
        }
        let mut keys: Vec<_> = self.refusals.keys().copied().collect();
        keys.sort();
        let text: Vec<&str> = keys
            .iter()
            .map(|k| self.refusals[k].as_str())
            .filter(|t| !t.is_empty())
            .collect();
        Some(if text.is_empty() {
            "Request declined by the model (refusal)".to_string()
        } else {
            format!(
                "Request declined by the model (refusal): {}",
                text.join("\n\n")
            )
        })
    }

    /// Process one SSE message. `event` is the SSE `event:` field; when a
    /// server sends only `data:` lines (the field then defaults to
    /// `"message"`), the event name is taken from the payload's `type`.
    pub(crate) fn handle(
        &mut self,
        event: &str,
        data: &str,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<Flow, ProviderError> {
        let owned_type;
        let event = if event.is_empty() || event == "message" {
            owned_type = serde_json::from_str::<TypeOnly>(data)
                .ok()
                .and_then(|t| t.kind)
                .unwrap_or_default();
            owned_type.as_str()
        } else {
            event
        };

        match event {
            "response.output_text.delta" => {
                let Some(ev) = self.parse::<TextDelta>(event, data) else {
                    return Ok(Flow::Continue);
                };
                let idx = self.text_slot(ev.output_index);
                if let Some(Content::Text { text }) = self.content.get_mut(idx) {
                    text.push_str(&ev.delta);
                }
                let _ = tx.send(StreamEvent::TextDelta {
                    content_index: idx,
                    delta: ev.delta,
                });
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let Some(ev) = self.parse::<ReasoningDelta>(event, data) else {
                    return Ok(Flow::Continue);
                };
                let (kind, part) = if event == "response.reasoning_summary_text.delta" {
                    (ReasoningKind::Summary, ev.summary_index)
                } else {
                    (ReasoningKind::Text, ev.content_index)
                };
                self.thinking_delta(ev.output_index, kind, part, ev.delta, tx);
            }
            "response.refusal.delta" => {
                let Some(ev) = self.parse::<RefusalDelta>(event, data) else {
                    return Ok(Flow::Continue);
                };
                self.refusal_delta(ev.output_index, ev.delta, tx);
            }
            "response.refusal.done" => {
                let Some(ev) = self.parse::<RefusalDone>(event, data) else {
                    return Ok(Flow::Continue);
                };
                self.refusal_done(ev.output_index, ev.refusal, tx);
            }
            "response.content_part.done" => {
                let Some(ev) = self.parse::<ContentPartEvent>(event, data) else {
                    return Ok(Flow::Continue);
                };
                if ev.part.kind.as_deref() == Some("refusal") {
                    let text = ev.part.refusal.unwrap_or_default();
                    self.refusal_done(ev.output_index, text, tx);
                }
            }
            "response.output_item.added" => {
                let Some(ev) = self.parse::<OutputItemEvent>(event, data) else {
                    return Ok(Flow::Continue);
                };
                match ev.item.kind.as_deref() {
                    Some("function_call") => {
                        self.open_call(ev.output_index, &ev.item, tx);
                    }
                    Some("message") => self.message_id(ev.output_index, ev.item.id.as_deref()),
                    _ => {}
                }
            }
            "response.function_call_arguments.delta" => {
                let Some(ev) = self.parse::<ArgumentsDelta>(event, data) else {
                    return Ok(Flow::Continue);
                };
                match self.find_call(ev.output_index, ev.item_id.as_deref()) {
                    Some(i) => {
                        let slot = &mut self.calls[i];
                        slot.arguments.push_str(&ev.delta);
                        let _ = tx.send(StreamEvent::ToolCallDelta {
                            content_index: slot.content_index,
                            delta: ev.delta,
                        });
                    }
                    None => warn!(
                        output_index = ?ev.output_index,
                        item_id = ?ev.item_id,
                        "{}: function_call_arguments.delta for an unknown output item; \
                         {} bytes of tool arguments dropped",
                        self.label,
                        ev.delta.len()
                    ),
                }
            }
            "response.function_call_arguments.done" => {
                let Some(ev) = self.parse::<ArgumentsDone>(event, data) else {
                    return Ok(Flow::Continue);
                };
                match self.find_call(ev.output_index, ev.item_id.as_deref()) {
                    Some(i) => self.set_final_arguments(i, ev.arguments, tx),
                    None => warn!(
                        output_index = ?ev.output_index,
                        item_id = ?ev.item_id,
                        "{}: function_call_arguments.done for an unknown output item; \
                         the call is dropped",
                        self.label
                    ),
                }
            }
            "response.output_item.done" => {
                let Some(ev) = self.parse::<OutputItemEvent>(event, data) else {
                    self.unreadable_item_done(data);
                    return Ok(Flow::Continue);
                };
                match ev.item.kind.as_deref() {
                    Some("function_call") => {
                        let i = match self.find_call(ev.output_index, ev.item.id.as_deref()) {
                            Some(i) => i,
                            // A server that skipped `output_item.added`.
                            None => self.open_call(ev.output_index, &ev.item, tx),
                        };
                        let slot = &mut self.calls[i];
                        if slot.call_id.is_empty() {
                            slot.call_id = ev.item.call_id.clone().unwrap_or_default();
                        }
                        if slot.name.is_empty() {
                            slot.name = ev.item.name.clone().unwrap_or_default();
                        }
                        if slot.item_id.is_none() {
                            slot.item_id = ev.item.id.clone();
                        }
                        if let Some(args) = ev.item.arguments {
                            self.set_final_arguments(i, args, tx);
                        }
                        self.end_call(i, tx);
                    }
                    Some("reasoning") => {
                        // The item as sent, wanted only for whole-item replay.
                        let raw = self.replay_origin.as_ref().and_then(|_| {
                            serde_json::from_str::<serde_json::Value>(data)
                                .ok()
                                .and_then(|value| value.get("item").cloned())
                        });
                        self.reasoning_done(ev.output_index, ev.item, raw, tx);
                    }
                    Some("message") => {
                        self.message_id(ev.output_index, ev.item.id.as_deref());
                        // Checked before any refusal below opens a text slot.
                        let streamed_text = self.text_slots.contains_key(&ev.output_index);
                        // A refusal part: authoritative even when nothing was
                        // streamed for it (`refusal_done` dedups streamed text).
                        let refusal: Option<String> = ev
                            .item
                            .content
                            .iter()
                            .filter(|p| p.kind.as_deref() == Some("refusal"))
                            .map(|p| p.refusal.clone().unwrap_or_default())
                            .reduce(|a, b| a + &b);
                        if let Some(refusal) = refusal {
                            self.refusal_done(ev.output_index, refusal, tx);
                        }
                        // A server that sent the text only in the finished item.
                        if streamed_text {
                            return Ok(Flow::Continue);
                        }
                        let text: String = ev
                            .item
                            .content
                            .iter()
                            .filter(|p| p.kind.as_deref() == Some("output_text"))
                            .filter_map(|p| p.text.as_deref())
                            .collect();
                        if !text.is_empty() {
                            let idx = self.text_slot(ev.output_index);
                            if let Some(Content::Text { text: t }) = self.content.get_mut(idx) {
                                t.push_str(&text);
                            }
                            let _ = tx.send(StreamEvent::TextDelta {
                                content_index: idx,
                                delta: text,
                            });
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" => {
                if let Some(resp) = self
                    .parse::<ResponseEvent>(event, data)
                    .and_then(|e| e.response)
                {
                    if let Some(u) = resp.usage {
                        self.usage = u.into_usage();
                        self.usage_seen = true;
                    }
                    if resp.status.as_deref() == Some("incomplete") {
                        self.incomplete(resp.incomplete_details);
                    }
                }
                return Ok(Flow::Done);
            }
            // Terminal events other than `response.completed`. Without these
            // arms the loop never breaks, the body closes, and the resulting
            // StreamEnded is retryable (#83) — re-running an already-billed
            // generation that would fail the same way again.
            "response.incomplete" => {
                let resp = self
                    .parse::<ResponseEvent>(event, data)
                    .and_then(|e| e.response);
                let details = match resp {
                    Some(r) => {
                        if let Some(u) = r.usage {
                            self.usage = u.into_usage();
                            self.usage_seen = true;
                        }
                        r.incomplete_details
                    }
                    None => None,
                };
                self.incomplete(details);
                return Ok(Flow::Done);
            }
            "response.failed" | "error" => {
                let err = classify_sse_error_event_redacted(data, &self.redactor);
                warn!("{} error: {}", self.label, err);
                return Err(err);
            }
            _ => debug!("{}: unhandled Responses event: {}", self.label, event),
        }
        Ok(Flow::Continue)
    }

    /// Finalize tool calls and return `(content, usage, stop_reason)`.
    pub(crate) fn finish(
        mut self,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) -> (Vec<Content>, Usage, StopReason) {
        for i in 0..self.calls.len() {
            self.end_call(i, tx);
        }
        for slot in &self.calls {
            let args = finalize_tool_arguments(&slot.name, &slot.arguments);
            self.content[slot.content_index] = Content::ToolCall {
                provider_metadata: None,
                id: slot.call_id.clone(),
                name: slot.name.clone(),
                arguments: args,
            };
        }

        self.record_following_ids();

        // A response without (readable) usage reports zero tokens, as the
        // other providers do: `Usage` has no "unknown" state. The structured
        // `usage_missing` field (as on Bedrock), emitted inside the loop's
        // `llm_stream` span, lets tracing/OTel consumers find these turns —
        // their cost reads as $0 though the request was billed.
        if !self.usage_seen {
            warn!(
                usage_missing = true,
                "{}: the response carried no usage; reporting zero tokens", self.label
            );
        }

        // A refusal (streamed, or in a finished item) is the most specific
        // verdict, as on the Anthropic provider: nothing overrides it.
        if !self.refusals.is_empty() {
            warn!("{}: the model declined the request (refusal)", self.label);
            self.stop_reason = StopReason::Refusal;
        }

        // Tool calls make this a ToolUse turn — unless the response was
        // incomplete (token limit), which is how a call ends up with unparsed
        // arguments, or refused. Length is kept so callers see it; the loop
        // still answers every tool call either way.
        let mut stop_reason = self.stop_reason;
        if !matches!(stop_reason, StopReason::Length | StopReason::Refusal)
            && !self.calls.is_empty()
        {
            stop_reason = StopReason::ToolUse;
        }
        (self.content, self.usage, stop_reason)
    }

    fn parse<T: for<'de> Deserialize<'de>>(&self, event: &str, data: &str) -> Option<T> {
        match serde_json::from_str(data) {
            Ok(v) => Some(v),
            Err(e) => {
                warn!(
                    "{}: could not parse {} payload: {}",
                    self.label,
                    event,
                    self.redactor.redact(&e.to_string())
                );
                None
            }
        }
    }

    /// Record why a response ended incomplete. `content_filter` is a refusal;
    /// every other reason (`max_output_tokens`, `max_messages`, `steered`, or
    /// none given) is reported as `Length`, as before.
    fn incomplete(&mut self, details: Option<IncompleteDetails>) {
        let reason = details.and_then(|d| d.reason);
        if reason.as_deref() == Some("content_filter") {
            warn!(
                "{}: response stopped by the content filter (incomplete_details.reason=content_filter)",
                self.label
            );
            self.filtered = reason;
            self.stop_reason = StopReason::Refusal;
        } else {
            self.stop_reason = StopReason::Length;
        }
    }

    /// Streamed refusal text: kept as the turn's text (the model's own
    /// explanation) and recorded for the stop reason.
    fn refusal_delta(
        &mut self,
        output_index: Option<usize>,
        delta: String,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) {
        self.refusals
            .entry(output_index)
            .or_default()
            .push_str(&delta);
        self.push_text(output_index, delta, tx);
    }

    /// The complete refusal text. Emits only what the deltas have not already
    /// delivered, so a server that sends both — or `refusal.done` and then the
    /// same part again in `content_part.done` / `output_item.done` — does not
    /// duplicate it.
    fn refusal_done(
        &mut self,
        output_index: Option<usize>,
        refusal: String,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) {
        let seen = self.refusals.entry(output_index).or_default();
        if *seen == refusal {
            return;
        }
        let Some(rest) = refusal.strip_prefix(seen.as_str()).map(str::to_string) else {
            debug!(
                "{}: final refusal text differs from the streamed deltas; keeping the streamed text",
                self.label
            );
            return;
        };
        *seen = refusal;
        if !rest.is_empty() {
            self.push_text(output_index, rest, tx);
        }
    }

    fn push_text(
        &mut self,
        output_index: Option<usize>,
        delta: String,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) {
        let idx = self.text_slot(output_index);
        if let Some(Content::Text { text }) = self.content.get_mut(idx) {
            text.push_str(&delta);
        }
        let _ = tx.send(StreamEvent::TextDelta {
            content_index: idx,
            delta,
        });
    }

    fn text_slot(&mut self, output_index: Option<usize>) -> usize {
        if let Some(&idx) = self.text_slots.get(&output_index) {
            return idx;
        }
        self.content.push(Content::Text {
            text: String::new(),
        });
        let idx = self.content.len() - 1;
        self.text_slots.insert(output_index, idx);
        idx
    }

    fn thinking_delta(
        &mut self,
        output_index: Option<usize>,
        kind: ReasoningKind,
        part: Option<u64>,
        delta: String,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) {
        let key = (output_index, kind);
        let (idx, sep) = match self.thinking_slots.get_mut(&key) {
            Some((idx, last_part)) => {
                // A new summary part (or reasoning content part) starts a new
                // paragraph rather than running into the previous one.
                let sep = part.is_some() && *last_part != part;
                *last_part = part;
                (*idx, sep)
            }
            None => {
                self.content.push(Content::thinking(String::new()));
                let idx = self.content.len() - 1;
                self.thinking_slots.insert(key, (idx, part));
                (idx, false)
            }
        };
        let delta = if sep { format!("\n\n{delta}") } else { delta };
        if let Some(Content::Thinking { thinking, .. }) = self.content.get_mut(idx) {
            thinking.push_str(&delta);
        }
        let _ = tx.send(StreamEvent::ThinkingDelta {
            content_index: idx,
            delta,
        });
    }

    /// A finished reasoning item. Its `encrypted_content`, when present, is
    /// kept on the item's thinking block (the summary block if one was
    /// streamed, else the raw-text block, else a new block) so it can be
    /// replayed on the next request. With whole-item replay, `raw` — the
    /// item as sent — is kept there instead, whatever it carries.
    fn reasoning_done(
        &mut self,
        output_index: Option<usize>,
        item: OutputItem,
        raw: Option<serde_json::Value>,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) {
        let existing = [ReasoningKind::Summary, ReasoningKind::Text]
            .iter()
            .find_map(|kind| self.thinking_slots.get(&(output_index, *kind)))
            .map(|(idx, _)| *idx);
        let summary_text: Vec<&str> = item
            .summary
            .iter()
            .filter_map(|p| p.get("text").and_then(serde_json::Value::as_str))
            .filter(|t| !t.is_empty())
            .collect();
        let content_text: Vec<&str> = item
            .content
            .iter()
            .filter(|part| part.kind.as_deref() == Some("reasoning_text"))
            .filter_map(|part| part.text.as_deref())
            .filter(|text| !text.is_empty())
            .collect();
        // Only with whole-item replay: elsewhere a finished item's
        // `content` was never shown, and stays so.
        let shown = if summary_text.is_empty() && self.replay_origin.is_some() {
            content_text
        } else {
            summary_text
        };
        let encrypted = item.encrypted_content.filter(|e| !e.is_empty());
        // The item as received, kept only when it is the JSON object it
        // should be: this is server data.
        let raw_item = match (&self.replay_origin, raw) {
            (Some(origin), Some(serde_json::Value::Object(item))) => Some((origin.clone(), item)),
            _ => None,
        };
        let preserve_raw = raw_item.is_some();
        let idx = match existing {
            Some(idx) => idx,
            // A server that sent the reasoning text only in the finished item.
            None if !shown.is_empty() => {
                let text = shown.join("\n\n");
                self.content.push(Content::thinking(text.clone()));
                let idx = self.content.len() - 1;
                self.thinking_slots
                    .insert((output_index, ReasoningKind::Summary), (idx, None));
                let _ = tx.send(StreamEvent::ThinkingDelta {
                    content_index: idx,
                    delta: text,
                });
                idx
            }
            // Nothing streamed, no visible text: a block only to carry the
            // provider reasoning payload.
            None if encrypted.is_some() || preserve_raw => {
                self.content.push(Content::thinking(String::new()));
                let idx = self.content.len() - 1;
                // Registered, so a repeated `done` for this item fills the
                // same block: a second one would be replayed as a second
                // item with the same id.
                self.thinking_slots
                    .insert((output_index, ReasoningKind::Summary), (idx, None));
                idx
            }
            None => {
                // Nothing to keep, but the items after it are its own.
                self.reasoning_bounds
                    .push((self.content.len(), output_index));
                return;
            }
        };
        self.reasoning_bounds.push((idx, output_index));
        let stored = if let Some((origin, mut stored)) = raw_item {
            stored.remove(CALL_IDS_KEY);
            stored.remove(MESSAGE_ID_KEY);
            stored.insert("type".into(), serde_json::json!("reasoning"));
            stored.insert(ORIGIN_KEY.into(), serde_json::json!(origin));
            serde_json::Value::Object(stored)
        } else if self.replay_origin.is_some() {
            // Whole-item mode keeps whole items only: one that did not
            // arrive as an object is never stored in the three-field form,
            // which would let it reach OpenAI's encrypted replay later.
            debug!(
                "{}: reasoning item that is not a JSON object; it will not be replayed",
                self.label
            );
            return;
        } else {
            let (Some(encrypted), Some(id)) = (encrypted, item.id) else {
                debug!(
                    "{}: reasoning item without encrypted_content (or id); it will not be replayed",
                    self.label
                );
                return;
            };
            serde_json::json!({
                "id": id,
                "summary": item.summary,
                "encrypted_content": encrypted,
            })
        };
        if let Some(Content::Thinking {
            redacted,
            redacted_protocol,
            ..
        }) = self.content.get_mut(idx)
        {
            *redacted = Some(stored.to_string());
            *redacted_protocol = Some(self.protocol);
            if !self.reasoning_blocks.contains(&idx) {
                self.reasoning_blocks.push(idx);
                self.reasoning_blocks.sort_unstable();
            }
        }
    }

    /// An `output_item.done` that could not be parsed. If it may have been a
    /// reasoning item (it says so, or its type cannot be read), the items
    /// after it may be its own: end the previous reasoning item's range
    /// here, so they are not replayed as that item's following items. Ending
    /// a range too early only loses ids, which makes the earlier item skip
    /// replay rather than be sent wrongly paired.
    fn unreadable_item_done(&mut self, data: &str) {
        let value: Option<serde_json::Value> = serde_json::from_str(data).ok();
        let kind = value
            .as_ref()
            .and_then(|v| v.get("item"))
            .and_then(|i| i.get("type"))
            .and_then(serde_json::Value::as_str);
        if matches!(kind, None | Some("reasoning")) {
            let output_index = value
                .as_ref()
                .and_then(|v| v.get("output_index"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|i| usize::try_from(i).ok());
            self.reasoning_bounds
                .push((self.content.len(), output_index));
        }
    }

    fn message_id(&mut self, output_index: Option<usize>, id: Option<&str>) {
        if let Some(id) = id.filter(|id| !id.is_empty()) {
            self.message_ids.insert(output_index, id.to_string());
        }
    }

    /// Add to each stored reasoning item the ids of the output items that
    /// followed it (up to the next reasoning item of any kind — stored or
    /// not, finished or only streamed): `call_ids` for its function calls,
    /// `message_id` for its first message. Content order is arrival order,
    /// which follows `output_index`.
    ///
    /// The range must end at *every* reasoning item: items after one that is
    /// not replayed (no encrypted content) are paired with it, and filing
    /// them under an earlier item would replay them with ids but without
    /// their own reasoning item, which the API rejects.
    ///
    /// A stored item whose first following output item arrived without an
    /// id (an empty `item_id`, a message with none) cannot be replayed with
    /// its paired item on OpenAI, which rejects that on every later request:
    /// its encrypted reasoning is dropped (the summary text stays), with a
    /// warning. With whole-item replay the item is kept: such an endpoint
    /// takes output items back in order without those ids.
    fn record_following_ids(&mut self) {
        let mut bounds = self.reasoning_bounds.clone();
        // Reasoning that streamed text but whose finished item never came.
        bounds.extend(
            self.thinking_slots
                .iter()
                .map(|((oi, _), (idx, _))| (*idx, *oi)),
        );
        for &r in &self.reasoning_blocks {
            // The item's own other block (raw text beside its summary) is
            // not a boundary. `rfind`: an empty reasoning item just before
            // this one left a bound at this same index (the index the next
            // block takes), and this item's own entry comes after it.
            let own = bounds
                .iter()
                .rfind(|(p, _)| *p == r)
                .and_then(|(_, oi)| *oi);
            let end = bounds
                .iter()
                .filter(|(p, oi)| *p > r && (own.is_none() || *oi != own))
                .map(|(p, _)| *p)
                .min()
                .unwrap_or(self.content.len());
            let in_region = |i: usize| i > r && i < end;
            let call_ids: serde_json::Map<String, serde_json::Value> = self
                .calls
                .iter()
                .filter(|c| in_region(c.content_index) && !c.call_id.is_empty())
                .filter_map(|c| {
                    let id = c.item_id.as_deref().filter(|id| !id.is_empty())?;
                    Some((c.call_id.clone(), serde_json::Value::from(id)))
                })
                .collect();
            let message_id = self
                .text_slots
                .iter()
                .filter(|(_, &i)| in_region(i))
                .filter_map(|(oi, &i)| self.message_ids.get(oi).map(|id| (i, id)))
                .min_by_key(|(i, _)| *i)
                .map(|(_, id)| id.clone());
            // The item the reasoning must be replayed with: the first output
            // item after it, and whether it came with an id.
            let first_call = self
                .calls
                .iter()
                .filter(|c| in_region(c.content_index))
                .map(|c| {
                    let has_id = !c.call_id.is_empty()
                        && c.item_id.as_deref().is_some_and(|id| !id.is_empty());
                    (c.content_index, has_id)
                })
                .min_by_key(|(i, _)| *i);
            let first_text = self
                .text_slots
                .iter()
                .filter(|(_, &i)| in_region(i))
                .map(|(oi, &i)| (i, self.message_ids.contains_key(oi)))
                .min_by_key(|(i, _)| *i);
            let first = match (first_call, first_text) {
                (Some(a), Some(b)) => Some(if a.0 < b.0 { a } else { b }),
                (a, b) => a.or(b),
            };
            if self.replay_origin.is_none() {
                if let Some((_, false)) = first {
                    if let Some(Content::Thinking {
                        redacted,
                        redacted_protocol,
                        ..
                    }) = self.content.get_mut(r)
                    {
                        *redacted = None;
                        *redacted_protocol = None;
                    }
                    warn!(
                        "{}: the output item after a reasoning item came without an id, so the \
                         reasoning item cannot be replayed with it; its encrypted reasoning is \
                         dropped",
                        self.label
                    );
                    continue;
                }
            }
            if call_ids.is_empty() && message_id.is_none() {
                continue;
            }
            let Some(Content::Thinking {
                redacted: Some(stored),
                ..
            }) = self.content.get_mut(r)
            else {
                continue;
            };
            let Ok(serde_json::Value::Object(mut item)) = serde_json::from_str(stored) else {
                continue;
            };
            if !call_ids.is_empty() {
                item.insert(CALL_IDS_KEY.into(), serde_json::Value::Object(call_ids));
            }
            if let Some(id) = message_id {
                item.insert(MESSAGE_ID_KEY.into(), serde_json::Value::from(id));
            }
            *stored = serde_json::Value::Object(item).to_string();
        }
    }

    fn open_call(
        &mut self,
        output_index: Option<usize>,
        item: &OutputItem,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) -> usize {
        let call_id = item.call_id.clone().unwrap_or_default();
        let name = item.name.clone().unwrap_or_default();
        // Placeholder, replaced in `finish` once the arguments are final.
        self.content.push(Content::ToolCall {
            provider_metadata: None,
            id: call_id.clone(),
            name: name.clone(),
            arguments: serde_json::Value::Null,
        });
        let content_index = self.content.len() - 1;
        let _ = tx.send(StreamEvent::ToolCallStart {
            content_index,
            id: call_id.clone(),
            name: name.clone(),
        });
        let arguments = item.arguments.clone().unwrap_or_default();
        if !arguments.is_empty() {
            let _ = tx.send(StreamEvent::ToolCallDelta {
                content_index,
                delta: arguments.clone(),
            });
        }
        self.calls.push(CallSlot {
            content_index,
            output_index,
            item_id: item.id.clone(),
            call_id,
            name,
            arguments,
            ended: false,
        });
        self.calls.len() - 1
    }

    /// Route by `output_index` first, then by item id.
    fn find_call(&self, output_index: Option<usize>, item_id: Option<&str>) -> Option<usize> {
        if let Some(oi) = output_index {
            if let Some(i) = self.calls.iter().position(|c| c.output_index == Some(oi)) {
                return Some(i);
            }
        }
        let id = item_id?;
        self.calls
            .iter()
            .position(|c| c.item_id.as_deref() == Some(id))
    }

    /// The complete argument text from a `.done` event replaces whatever the
    /// deltas accumulated. If it extends what was streamed (including the
    /// no-deltas case), the missing suffix is emitted as one more delta so
    /// event consumers see the whole text.
    fn set_final_arguments(
        &mut self,
        i: usize,
        arguments: String,
        tx: &mpsc::UnboundedSender<StreamEvent>,
    ) {
        let label = self.label;
        let slot = &mut self.calls[i];
        if slot.arguments == arguments {
            return;
        }
        if let Some(rest) = arguments.strip_prefix(slot.arguments.as_str()) {
            let _ = tx.send(StreamEvent::ToolCallDelta {
                content_index: slot.content_index,
                delta: rest.to_string(),
            });
        } else {
            debug!(
                "{}: final arguments for call {} differ from the streamed deltas; using the final text",
                label, slot.call_id
            );
        }
        slot.arguments = arguments;
    }

    fn end_call(&mut self, i: usize, tx: &mpsc::UnboundedSender<StreamEvent>) {
        let slot = &mut self.calls[i];
        if !slot.ended {
            slot.ended = true;
            let _ = tx.send(StreamEvent::ToolCallEnd {
                content_index: slot.content_index,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Wire types. Every field is optional/defaulted so a missing field degrades to
// a warning or a fallback route instead of dropping the whole event.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct TypeOnly {
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct TextDelta {
    delta: String,
    #[serde(default)]
    output_index: Option<usize>,
}

#[derive(Deserialize)]
struct ReasoningDelta {
    delta: String,
    #[serde(default)]
    output_index: Option<usize>,
    /// `response.reasoning_summary_text.delta`
    #[serde(default)]
    summary_index: Option<u64>,
    /// `response.reasoning_text.delta`
    #[serde(default)]
    content_index: Option<u64>,
}

#[derive(Deserialize)]
struct ArgumentsDelta {
    delta: String,
    #[serde(default)]
    output_index: Option<usize>,
    #[serde(default)]
    item_id: Option<String>,
}

#[derive(Deserialize)]
struct ArgumentsDone {
    arguments: String,
    #[serde(default)]
    output_index: Option<usize>,
    #[serde(default)]
    item_id: Option<String>,
}

#[derive(Deserialize)]
struct RefusalDelta {
    delta: String,
    #[serde(default)]
    output_index: Option<usize>,
}

#[derive(Deserialize)]
struct RefusalDone {
    #[serde(default)]
    refusal: String,
    #[serde(default)]
    output_index: Option<usize>,
}

#[derive(Deserialize)]
struct ContentPartEvent {
    #[serde(default)]
    output_index: Option<usize>,
    part: OutputPart,
}

#[derive(Deserialize)]
struct OutputItemEvent {
    #[serde(default)]
    output_index: Option<usize>,
    item: OutputItem,
}

#[derive(Deserialize)]
struct OutputItem {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
    /// `message` items: output parts.
    #[serde(default, deserialize_with = "null_as_default")]
    content: Vec<OutputPart>,
    /// `reasoning` items: `{"type": "summary_text", "text"}` parts, kept as
    /// sent for replay.
    #[serde(default, deserialize_with = "null_as_default")]
    summary: Vec<serde_json::Value>,
    /// `reasoning` items: the encrypted reasoning, when requested.
    #[serde(default)]
    encrypted_content: Option<String>,
}

/// A field sent as explicit `null` reads as its default, like a missing one.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct OutputPart {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    text: Option<String>,
    /// `refusal` parts.
    #[serde(default)]
    refusal: Option<String>,
}

#[derive(Deserialize)]
struct ResponseEvent {
    #[serde(default)]
    response: Option<ResponseData>,
}

#[derive(Deserialize)]
struct ResponseData {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    usage: Option<ResponseUsage>,
    #[serde(default)]
    incomplete_details: Option<IncompleteDetails>,
}

#[derive(Deserialize)]
struct IncompleteDetails {
    #[serde(default)]
    reason: Option<String>,
}

// Counts use `null_as_zero`: `#[serde(default)]` covers a missing key only,
// and one explicit `null` would otherwise fail the whole terminal event.
#[derive(Deserialize)]
struct ResponseUsage {
    #[serde(default, deserialize_with = "null_as_zero")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    output_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    total_tokens: u64,
    #[serde(default)]
    input_tokens_details: Option<InputTokensDetails>,
}

#[derive(Deserialize, Default)]
struct InputTokensDetails {
    #[serde(default, deserialize_with = "null_as_zero")]
    cached_tokens: u64,
    #[serde(default, deserialize_with = "null_as_zero")]
    cache_write_tokens: u64,
}

impl ResponseUsage {
    /// `input_tokens` is the whole prompt, cache hits and cache writes
    /// included. [`Usage::input`] is the *uncached* remainder — the same
    /// convention as the Anthropic and OpenAI-compatible providers — so each
    /// bucket is priced at its own rate by `CostConfig::cost_usd`, which still
    /// sums all three to pick a context tier.
    fn into_usage(self) -> Usage {
        let d = self.input_tokens_details.unwrap_or_default();
        Usage {
            input: self
                .input_tokens
                .saturating_sub(d.cached_tokens)
                .saturating_sub(d.cache_write_tokens),
            output: self.output_tokens,
            cache_read: d.cached_tokens,
            cache_write: d.cache_write_tokens,
            total_tokens: self.total_tokens,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_splits_cache_read_and_write_out_of_input() {
        let u: ResponseUsage = serde_json::from_str(
            r#"{"input_tokens":1000,"input_tokens_details":{"cached_tokens":600,"cache_write_tokens":300},
                "output_tokens":50,"output_tokens_details":{"reasoning_tokens":10},"total_tokens":1050}"#,
        )
        .unwrap();
        let u = u.into_usage();
        assert_eq!(u.input, 100);
        assert_eq!(u.cache_read, 600);
        assert_eq!(u.cache_write, 300);
        assert_eq!(u.output, 50);
        assert_eq!(u.total_tokens, 1050);
    }

    #[test]
    fn usage_tolerates_explicit_nulls() {
        let u: ResponseUsage = serde_json::from_str(
            r#"{"input_tokens":10,"input_tokens_details":{"cached_tokens":4,"cache_write_tokens":null},
                "output_tokens":null,"output_tokens_details":null,"total_tokens":null}"#,
        )
        .unwrap();
        let u = u.into_usage();
        assert_eq!((u.input, u.cache_read, u.cache_write), (6, 4, 0));
        assert_eq!((u.output, u.total_tokens), (0, 0));
        let u: ResponseUsage =
            serde_json::from_str(r#"{"input_tokens":3,"input_tokens_details":null}"#).unwrap();
        assert_eq!(u.into_usage().input, 3);
    }

    #[test]
    fn usage_without_details_is_all_uncached() {
        let u: ResponseUsage =
            serde_json::from_str(r#"{"input_tokens":5,"output_tokens":1,"total_tokens":6}"#)
                .unwrap();
        let u = u.into_usage();
        assert_eq!((u.input, u.cache_read, u.cache_write), (5, 0, 0));
    }

    #[test]
    fn data_only_messages_take_the_event_name_from_type() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = ResponsesStreamState::new("test", ApiProtocol::OpenAiResponses);
        s.handle(
            "message",
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"hi"}"#,
            &tx,
        )
        .unwrap();
        let (content, _, _) = s.finish(&tx);
        assert!(matches!(&content[0], Content::Text { text } if text == "hi"));
    }

    /// Feed `events` (JSON objects with a `type`) and finish.
    fn stream(events: &[serde_json::Value]) -> (Vec<Content>, Usage, StopReason) {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = ResponsesStreamState::new("test", ApiProtocol::OpenAiResponses);
        for e in events {
            s.handle(e["type"].as_str().unwrap(), &e.to_string(), &tx)
                .unwrap();
        }
        s.finish(&tx)
    }

    fn reasoning_done(oi: usize, id: &str) -> serde_json::Value {
        serde_json::json!({"type": "response.output_item.done", "output_index": oi,
            "item": {"type": "reasoning", "id": id, "summary": [],
                     "encrypted_content": format!("enc-{id}")}})
    }

    fn call_done(oi: usize, item_id: &str, call_id: &str) -> serde_json::Value {
        serde_json::json!({"type": "response.output_item.done", "output_index": oi,
            "item": {"type": "function_call", "id": item_id, "call_id": call_id,
                     "name": "read_file", "arguments": "{}"}})
    }

    fn completed() -> serde_json::Value {
        serde_json::json!({"type": "response.completed", "response": {"status": "completed",
            "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4}}})
    }

    fn stored(content: &[Content], i: usize) -> Option<serde_json::Value> {
        match &content[i] {
            Content::Thinking {
                redacted: Some(data),
                ..
            } => Some(serde_json::from_str(data).unwrap()),
            _ => None,
        }
    }

    /// The call after a stored reasoning item came without an item id: the
    /// reasoning cannot be replayed with its paired item, so its encrypted
    /// part is dropped, with a warning. Positive control: with the id it is
    /// kept and records it.
    #[test]
    fn reasoning_whose_following_item_has_no_id_is_not_stored() {
        // (The warning is not asserted here: log capture is racy in the
        // shared unit-test binary.)
        let (content, _, _) = stream(&[
            reasoning_done(0, "rs_1"),
            call_done(1, "", "call_1"),
            completed(),
        ]);
        assert!(stored(&content, 0).is_none(), "{content:?}");

        let (content, _, _) = stream(&[
            reasoning_done(0, "rs_1"),
            call_done(1, "fc_1", "call_1"),
            completed(),
        ]);
        assert_eq!(
            stored(&content, 0).unwrap()[CALL_IDS_KEY],
            serde_json::json!({"call_1": "fc_1"})
        );
    }

    /// The same for a message after the reasoning that came without an id.
    #[test]
    fn reasoning_whose_following_message_has_no_id_is_not_stored() {
        let (content, _, _) = stream(&[
            reasoning_done(0, "rs_1"),
            serde_json::json!({"type": "response.output_text.delta", "output_index": 1,
                               "delta": "Hi."}),
            completed(),
        ]);
        assert!(stored(&content, 0).is_none(), "{content:?}");
    }

    /// A reasoning `output_item.done` that cannot be parsed still ends the
    /// previous reasoning item's range: the call after it is not recorded as
    /// the earlier item's following item, and the earlier item is then not
    /// replayed (its first following item has no id of its own).
    #[test]
    fn an_unreadable_reasoning_item_ends_the_previous_range() {
        let broken = serde_json::json!({"type": "response.output_item.done", "output_index": 1,
            "item": {"type": "reasoning", "id": "rs_2", "summary": 5}});
        let (content, _, _) = stream(&[
            reasoning_done(0, "rs_1"),
            broken,
            call_done(2, "fc_2", "call_2"),
            completed(),
        ]);
        let rs_1 = stored(&content, 0).expect("nothing followed rs_1 in its own range");
        assert!(rs_1.get(CALL_IDS_KEY).is_none(), "{rs_1}");

        // The next request does not pair rs_1 with fc_2: it is not replayed.
        let mut config = crate::provider::StreamConfig::new("gpt-5.5", "k");
        config.model_config = Some(
            crate::provider::ModelConfig::openai_responses("gpt-5.5", "GPT-5.5")
                .with_encrypted_reasoning(true),
        );
        config.messages = vec![
            crate::types::Message::user("go"),
            crate::types::Message::assistant(
                content,
                StopReason::ToolUse,
                "gpt-5.5",
                "openai",
                Usage::default(),
            ),
        ];
        let body = super::super::responses_request::build_request_body(
            &config,
            ApiProtocol::OpenAiResponses,
        );
        let input = body["input"].as_array().unwrap();
        assert!(!input.iter().any(|i| i["type"] == "reasoning"), "{input:?}");
    }

    #[test]
    fn a_whole_item_with_encrypted_content_is_echoed_unchanged() {
        let item = serde_json::json!({
            "type": "reasoning",
            "id": "rs_enc",
            "summary": [{"type": "summary_text", "text": "Summary"}],
            "content": [{"type": "reasoning_text", "text": "Detail"}],
            "encrypted_content": "encrypted-blob",
            "signature": "sig_enc"
        });
        let reasoning = serde_json::json!({
            "type": "response.output_item.done", "output_index": 0, "item": item
        });
        let message = serde_json::json!({
            "type": "response.output_item.done", "output_index": 1,
            "item": {"type": "message", "id": "msg_enc", "role": "assistant",
                     "content": [{"type": "output_text", "text": "Answer"}]}
        });
        let (content, _, _) = stream_with_reasoning_replay(&[reasoning, message, completed()]);
        let mc = replay_model("some/model");
        let mut config = crate::provider::StreamConfig::new(mc.id.clone(), "key");
        config.model_config = Some(mc);
        config.messages = vec![
            crate::types::Message::user("go"),
            crate::types::Message::assistant(
                content,
                StopReason::Stop,
                "some/model",
                "gateway",
                Usage::default(),
            ),
        ];
        let body = super::super::responses_request::build_request_body(
            &config,
            ApiProtocol::OpenAiResponses,
        );
        assert!(body.get("include").is_none(), "{body}");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[1], item, "{input:?}");
    }

    /// A Responses endpoint with whole-item reasoning replay switched on.
    fn replay_model(id: &str) -> crate::provider::ModelConfig {
        let mut mc = crate::provider::ModelConfig::custom(
            ApiProtocol::OpenAiResponses,
            "gateway",
            "https://gw.example/api/v1?key=not-part-of-the-origin",
            id,
            "Some model",
        )
        .with_reasoning_item_replay(true);
        mc.reasoning = true;
        mc
    }

    /// The request that follows an assistant turn holding `content`.
    fn request_after(content: Vec<Content>, mc: crate::provider::ModelConfig) -> serde_json::Value {
        let mut config = crate::provider::StreamConfig::new(mc.id.clone(), "key");
        let api = mc.api;
        config.messages = vec![
            crate::types::Message::user("go"),
            crate::types::Message::assistant(
                content,
                StopReason::Stop,
                mc.id.clone(),
                mc.provider.clone(),
                Usage::default(),
            ),
        ];
        config.model_config = Some(mc);
        super::super::responses_request::build_request_body(&config, api)
    }

    fn reasoning_items(body: &serde_json::Value) -> Vec<&serde_json::Value> {
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .collect()
    }

    fn plain_reasoning_then_message() -> [serde_json::Value; 3] {
        [
            serde_json::json!({
                "type": "response.output_item.done", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_plain", "summary": [],
                         "content": [{"type": "reasoning_text", "text": "Think it through"}],
                         "signature": "sig_plain"}
            }),
            serde_json::json!({
                "type": "response.output_item.done", "output_index": 1,
                "item": {"type": "message", "id": "msg_1", "role": "assistant",
                         "content": [{"type": "output_text", "text": "Answer"}]}
            }),
            completed(),
        ]
    }

    /// A whole item goes back only to the endpoint and model it came from:
    /// not to another model there, another endpoint, the same endpoint with
    /// replay off, or OpenAI (even carrying `encrypted_content`, and even
    /// with encrypted replay on).
    #[test]
    fn a_whole_reasoning_item_is_replayed_only_where_it_came_from() {
        let (content, _, _) = stream_with_reasoning_replay(&plain_reasoning_then_message());
        let stored_item = stored(&content, 0).expect("stored");
        let origin = stored_item[ORIGIN_KEY].as_str().unwrap();
        // Scheme, host and port as text, the path only as a digest, the
        // query not at all, then the model.
        assert!(origin.starts_with("https://gw.example#"), "{origin}");
        assert!(origin.ends_with(" some/model"), "{origin}");
        assert!(
            !origin.contains("api/v1") && !origin.contains("not-part"),
            "{origin}"
        );

        let same = request_after(content.clone(), replay_model("some/model"));
        assert_eq!(reasoning_items(&same).len(), 1);
        // The private keys never go on the wire.
        for key in [ORIGIN_KEY, CALL_IDS_KEY, MESSAGE_ID_KEY] {
            assert!(reasoning_items(&same)[0].get(key).is_none(), "{key}");
        }

        let other_model = request_after(content.clone(), replay_model("other/model"));
        assert!(reasoning_items(&other_model).is_empty(), "{other_model}");

        let mut elsewhere = replay_model("some/model");
        elsewhere.base_url = "https://other.example/api/v1".into();
        let elsewhere = request_after(content.clone(), elsewhere);
        assert!(reasoning_items(&elsewhere).is_empty(), "{elsewhere}");

        // Another deployment on the same host (the path differs).
        let mut tenant = replay_model("some/model");
        tenant.base_url = "https://gw.example/tenant-b/v1".into();
        let tenant = request_after(content.clone(), tenant);
        assert!(reasoning_items(&tenant).is_empty(), "{tenant}");

        let off = replay_model("some/model").with_reasoning_item_replay(false);
        let off = request_after(content.clone(), off);
        assert!(reasoning_items(&off).is_empty(), "{off}");

        // An encrypted whole item, offered to OpenAI's encrypted replay.
        let mut encrypted = plain_reasoning_then_message();
        encrypted[0]["item"]["encrypted_content"] = serde_json::json!("blob");
        let (content, _, _) = stream_with_reasoning_replay(&encrypted);
        let openai = crate::provider::ModelConfig::openai_responses("gpt-5.5", "GPT-5.5")
            .with_encrypted_reasoning(true);
        let openai = request_after(content, openai);
        assert!(reasoning_items(&openai).is_empty(), "{openai}");
    }

    /// The other direction: OpenAI's encrypted item (this crate's own
    /// three-field form) is not sent to an endpoint with whole-item replay.
    #[test]
    fn an_encrypted_item_from_openai_is_not_sent_to_a_whole_item_endpoint() {
        let mut events = plain_reasoning_then_message();
        events[0]["item"]["encrypted_content"] = serde_json::json!("blob");
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = ResponsesStreamState::new("test", ApiProtocol::OpenAiResponses);
        for e in &events {
            s.handle(e["type"].as_str().unwrap(), &e.to_string(), &tx)
                .unwrap();
        }
        let (content, _, _) = s.finish(&tx);
        let stored_item = stored(&content, 0).expect("stored");
        assert!(stored_item.get(ORIGIN_KEY).is_none());

        let openai = crate::provider::ModelConfig::openai_responses("gpt-5.5", "GPT-5.5")
            .with_encrypted_reasoning(true);
        assert_eq!(
            reasoning_items(&request_after(content.clone(), openai)).len(),
            1
        );
        let gateway = request_after(content, replay_model("some/model"));
        assert!(reasoning_items(&gateway).is_empty(), "{gateway}");
    }

    /// A server that sends `done` twice for a reasoning item with no text:
    /// the item is stored once, so it is replayed once.
    #[test]
    fn a_repeated_done_for_a_textless_item_is_stored_once() {
        let reasoning = serde_json::json!({
            "type": "response.output_item.done", "output_index": 0,
            "item": {"type": "reasoning", "id": "rs_twice", "summary": [], "signature": "sig"}
        });
        let message = serde_json::json!({
            "type": "response.output_item.done", "output_index": 1,
            "item": {"type": "message", "id": "msg_1", "role": "assistant",
                     "content": [{"type": "output_text", "text": "Answer"}]}
        });
        let (content, _, _) =
            stream_with_reasoning_replay(&[reasoning.clone(), reasoning, message, completed()]);
        let thinking = content
            .iter()
            .filter(|c| matches!(c, Content::Thinking { .. }))
            .count();
        assert_eq!(thinking, 1, "{content:?}");
        let request = request_after(content, replay_model("some/model"));
        assert_eq!(reasoning_items(&request).len(), 1, "{request}");
    }

    /// Server data that is not the object it should be is not kept, and
    /// never a panic.
    #[test]
    fn a_reasoning_item_that_is_not_an_object_is_not_kept() {
        // An array reads as the item struct field by field: this one has
        // an id and encrypted content, enough for the three-field form.
        let odd = serde_json::json!({
            "type": "response.output_item.done", "output_index": 0,
            "item": ["reasoning", "rs_odd", null, null, null, [], [], "blob"]
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut config = crate::provider::StreamConfig::new("some/model", "key");
        config.model_config = Some(replay_model("some/model"));
        let mut s = ResponsesStreamState::new_with_reasoning_replay(
            "test",
            ApiProtocol::OpenAiResponses,
            super::super::responses_request::reasoning_origin(&config),
        );
        let _ = s.handle("response.output_item.done", &odd.to_string(), &tx);
        let _ = s.handle("response.completed", &completed().to_string(), &tx);
        let (content, _, _) = s.finish(&tx);
        assert!(
            content.iter().all(|c| !matches!(
                c,
                Content::Thinking {
                    redacted: Some(_),
                    ..
                }
            )),
            "{content:?}"
        );
    }

    /// An item that is not replayed leaves the items after it without their
    /// ids: an id is only sent beside the reasoning it was paired with.
    #[test]
    fn items_after_reasoning_that_is_not_replayed_get_no_id() {
        let events = [
            serde_json::json!({
                "type": "response.output_item.done", "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_plain", "summary": [],
                         "content": [{"type": "reasoning_text", "text": "Think"}]}
            }),
            serde_json::json!({
                "type": "response.output_item.done", "output_index": 1,
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                         "name": "read_file", "arguments": "{}"}
            }),
            completed(),
        ];
        let (content, _, _) = stream_with_reasoning_replay(&events);
        let call = |body: &serde_json::Value| {
            body["input"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["type"] == "function_call")
                .cloned()
                .expect("the call is sent")
        };
        let same = request_after(content.clone(), replay_model("some/model"));
        assert_eq!(reasoning_items(&same).len(), 1);
        assert_eq!(call(&same)["id"], "fc_1");

        let other = request_after(content, replay_model("other/model"));
        assert!(reasoning_items(&other).is_empty(), "{other}");
        assert!(call(&other).get("id").is_none(), "{other}");
    }

    /// Without whole-item replay a finished item's `content` text is not
    /// shown and not stored, as before.
    #[test]
    fn plain_reasoning_content_is_ignored_without_whole_item_replay() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut s = ResponsesStreamState::new("test", ApiProtocol::OpenAiResponses);
        for e in &plain_reasoning_then_message() {
            s.handle(e["type"].as_str().unwrap(), &e.to_string(), &tx)
                .unwrap();
        }
        let (content, _, _) = s.finish(&tx);
        assert!(
            content
                .iter()
                .all(|c| !matches!(c, Content::Thinking { .. })),
            "{content:?}"
        );
    }

    fn stream_with_reasoning_replay(
        events: &[serde_json::Value],
    ) -> (Vec<Content>, Usage, StopReason) {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut config = crate::provider::StreamConfig::new("some/model", "key");
        config.model_config = Some(replay_model("some/model"));
        let mut s = ResponsesStreamState::new_with_reasoning_replay(
            "test",
            ApiProtocol::OpenAiResponses,
            super::super::responses_request::reasoning_origin(&config),
        );
        for e in events {
            s.handle(e["type"].as_str().unwrap(), &e.to_string(), &tx)
                .unwrap();
        }
        s.finish(&tx)
    }

    #[test]
    fn whole_plain_reasoning_items_are_kept_and_replayed() {
        let reasoning = serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "reasoning",
                "id": "rs_plain",
                "summary": [],
                "content": [{"type": "reasoning_text", "text": "Think it through"}],
                "signature": "sig_plain"
            }
        });
        let message = serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "type": "message",
                "id": "msg_1",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Answer"}]
            }
        });
        let (content, _, _) = stream_with_reasoning_replay(&[reasoning, message, completed()]);
        let stored_item = stored(&content, 0).expect("plain reasoning stored");
        assert_eq!(stored_item["signature"], "sig_plain");
        assert_eq!(stored_item["content"][0]["text"], "Think it through");
        assert_eq!(stored_item[MESSAGE_ID_KEY], serde_json::json!("msg_1"));

        let mc = replay_model("some/model");
        let mut config = crate::provider::StreamConfig::new(mc.id.clone(), "key");
        config.model_config = Some(mc);
        config.messages = vec![
            crate::types::Message::user("go"),
            crate::types::Message::assistant(
                content,
                StopReason::Stop,
                "some/model",
                "gateway",
                Usage::default(),
            ),
        ];
        let body = super::super::responses_request::build_request_body(
            &config,
            ApiProtocol::OpenAiResponses,
        );
        assert!(body.get("include").is_none(), "{body}");
        let input = body["input"].as_array().unwrap();
        assert_eq!(
            input[1],
            serde_json::json!({
                "type": "reasoning",
                "id": "rs_plain",
                "summary": [],
                "content": [{"type": "reasoning_text", "text": "Think it through"}],
                "signature": "sig_plain"
            }),
            "{input:?}"
        );
        assert_eq!(input[2]["type"], "message");
        assert_eq!(input[2]["id"], "msg_1");
    }

    #[test]
    fn whole_reasoning_before_an_idless_call_is_replayed() {
        let reasoning = serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "reasoning",
                "id": "rs_plain",
                "summary": [],
                "content": [{"type": "reasoning_text", "text": "Think it through"}],
                "signature": "sig_plain"
            }
        });
        let call = serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "type": "function_call",
                "call_id": "call_1",
                "name": "read_file",
                "arguments": "{}"
            }
        });
        let (content, _, _) = stream_with_reasoning_replay(&[reasoning, call, completed()]);
        assert!(
            stored(&content, 0).is_some(),
            "whole-item reasoning must not be dropped for an id-less following call: {content:?}"
        );

        let mc = replay_model("some/model");
        let mut config = crate::provider::StreamConfig::new(mc.id.clone(), "key");
        config.model_config = Some(mc);
        config.messages = vec![
            crate::types::Message::user("go"),
            crate::types::Message::assistant(
                content,
                StopReason::ToolUse,
                "some/model",
                "gateway",
                Usage::default(),
            ),
        ];
        let body = super::super::responses_request::build_request_body(
            &config,
            ApiProtocol::OpenAiResponses,
        );
        assert!(body.get("include").is_none(), "{body}");
        let input = body["input"].as_array().unwrap();
        let reasoning_index = input
            .iter()
            .position(|item| item["type"] == "reasoning")
            .expect("reasoning replayed");
        assert_eq!(input[reasoning_index]["id"], "rs_plain");
        assert_eq!(input[reasoning_index]["signature"], "sig_plain");
        let call_index = input
            .iter()
            .position(|item| item["type"] == "function_call")
            .expect("function call replayed");
        assert!(reasoning_index < call_index, "{input:?}");
        assert_eq!(input[call_index]["call_id"], "call_1");
        assert!(input[call_index].get("id").is_none(), "{input:?}");
    }

    /// A completed response without usage reports zero tokens (and warns
    /// with `usage_missing`, not asserted: log capture is racy in the shared
    /// unit-test binary); with usage, the usage is read.
    #[test]
    fn a_response_without_usage_reports_zero() {
        let done = serde_json::json!({"type": "response.completed",
                                      "response": {"status": "completed"}});
        let (_, usage, _) = stream(&[done]);
        assert_eq!(usage, Usage::default());

        let (_, usage, _) = stream(&[completed()]);
        assert_eq!(usage.input, 3);
    }
}

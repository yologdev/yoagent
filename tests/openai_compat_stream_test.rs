//! Streaming tests for `OpenAiCompatProvider` against a local mock server.
//!
//! Covers the DONE-less close behavior (issue #76): some providers (MiniMax
//! confirmed in the field) close the SSE connection without the
//! OpenAI-standard `data: [DONE]` terminator, which surfaces as
//! `reqwest_eventsource::Error::StreamEnded`. After a `finish_reason` that
//! close is a completed response and must finish cleanly; before any
//! `finish_reason` it is genuine truncation and must stay an error.

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use yoagent::provider::{ModelConfig, OpenAiCompatProvider, StreamConfig, StreamProvider};
use yoagent::types::*;

fn chunk(json: &str) -> String {
    format!("data: {json}\n\n")
}

fn stream_config(base_url: &str) -> StreamConfig {
    let mut mc = ModelConfig::minimax("MiniMax-M2.7", "MiniMax M2.7");
    mc.base_url = base_url.to_string();
    let mut config = StreamConfig::new("MiniMax-M2.7", "test-key");
    config.system_prompt = "test".into();
    config.messages = vec![Message::user("hi")];
    config.max_tokens = Some(256);
    config.model_config = Some(mc);
    config
}

async fn run_stream(config: StreamConfig) -> Result<Message, yoagent::provider::ProviderError> {
    let (tx, _rx) = mpsc::unbounded_channel();
    OpenAiCompatProvider
        .stream(config, tx, CancellationToken::new())
        .await
}

/// DONE-less close AFTER finish_reason (MiniMax's normal ending): the
/// response is complete — clean finish with accumulated content, no error.
#[tokio::test]
async fn test_stream_ended_after_finish_reason_is_clean_eof() {
    let server = MockServer::start().await;
    let body = [
        chunk(r#"{"choices":[{"delta":{"content":"Hello"},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{"content":" world"},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{},"finish_reason":"stop","index":0}]}"#),
        // No `data: [DONE]` — the body just ends.
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(body, "text/event-stream"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let msg = run_stream(stream_config(&server.uri()))
        .await
        .expect("DONE-less close after finish_reason must not be an error");

    let Message::Assistant {
        content,
        stop_reason,
        ..
    } = &msg
    else {
        panic!("expected assistant message");
    };
    assert_eq!(*stop_reason, StopReason::Stop);
    assert!(
        matches!(&content[0], Content::Text { text } if text == "Hello world"),
        "accumulated content must survive the DONE-less close: {content:?}"
    );
}

/// DONE-less close BEFORE any finish_reason: genuine mid-stream truncation —
/// must remain an error (retry semantics stay honest for real drops).
#[tokio::test]
async fn test_stream_ended_without_finish_reason_is_error() {
    let server = MockServer::start().await;
    let body = chunk(r#"{"choices":[{"delta":{"content":"Hel"},"index":0}]}"#);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(body, "text/event-stream"),
        )
        .mount(&server)
        .await;

    let result = run_stream(stream_config(&server.uri())).await;
    assert!(
        result.is_err(),
        "truncation before finish_reason must stay an error, got {result:?}"
    );
}

/// DONE-less close where a usage chunk arrives AFTER finish_reason (the
/// OpenAI `stream_options.include_usage` shape): usage must be captured.
#[tokio::test]
async fn test_usage_chunk_after_finish_reason_survives_doneless_close() {
    let server = MockServer::start().await;
    let body = [
        chunk(r#"{"choices":[{"delta":{"content":"Hi"},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{},"finish_reason":"stop","index":0}]}"#),
        chunk(r#"{"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#),
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(body, "text/event-stream"),
        )
        .mount(&server)
        .await;

    let msg = run_stream(stream_config(&server.uri()))
        .await
        .expect("clean");
    let Message::Assistant { usage, .. } = &msg else {
        panic!("expected assistant");
    };
    assert_eq!(
        usage.input, 7,
        "usage chunk after finish_reason must be captured"
    );
    assert_eq!(usage.output, 3);
}

/// A tool call split across chunks reassembles into the arguments the model
/// sent.
///
/// This module backs 15+ providers — OpenAI, Groq, Together, DeepSeek,
/// Fireworks, Mistral, xAI — and had three tests, none of which touched tool
/// calls at all. Argument streaming is the fiddliest part of the format and the
/// part with the widest blast radius.
#[tokio::test]
async fn tool_call_arguments_reassemble_across_chunks() {
    let server = MockServer::start().await;
    let body = format!(
        "{}{}{}{}",
        chunk(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"search","arguments":"{\"q\":"}}]}}]}"#
        ),
        chunk(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"rust\"}"}}]}}]}"#
        ),
        chunk(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let message = run_stream(stream_config(&server.uri()))
        .await
        .expect("stream should complete");
    let Message::Assistant { content, .. } = &message else {
        panic!("expected assistant message");
    };
    let args = content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall {
                name, arguments, ..
            } if name == "search" => Some(arguments),
            _ => None,
        })
        .expect("the tool call must reach the caller");
    assert_eq!(
        *args,
        serde_json::json!({"q": "rust"}),
        "arguments split across chunks must reassemble, not truncate at the first"
    );
}

/// A tool with no parameters is callable here too.
///
/// The Anthropic sibling of this shipped a bug: an empty argument stream was
/// treated as malformed and failed the whole turn. Here the empty buffer is
/// resolved to `{}` explicitly by `parse_tool_arguments`, while a *non-empty*
/// buffer that fails to parse is marked instead (see the next test). Pinned so
/// the two stay distinct.
#[tokio::test]
async fn a_zero_argument_tool_call_is_usable() {
    let server = MockServer::start().await;
    let body = format!(
        "{}{}{}",
        chunk(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"list_files","arguments":""}}]}}]}"#
        ),
        chunk(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let message = run_stream(stream_config(&server.uri()))
        .await
        .expect("stream should complete");
    let Message::Assistant {
        content,
        stop_reason,
        ..
    } = &message
    else {
        panic!("expected assistant message");
    };
    assert_eq!(
        *stop_reason,
        StopReason::ToolUse,
        "a no-argument tool call is a usable turn"
    );
    let args = content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall {
                name, arguments, ..
            } if name == "list_files" => Some(arguments),
            _ => None,
        })
        .expect("the tool call must reach the caller");
    assert_eq!(*args, serde_json::json!({}));
}

/// Truncated arguments are marked unparsed, never defaulted to `{}` (#167).
///
/// This used to pin a divergence: Anthropic fails the turn on unparseable tool
/// arguments, while this module fell back to `{}` and warned — so the tool ran
/// on its defaults instead of what the model asked for. Now the raw text is
/// kept under the unparsed marker, and the agent loop answers the call with an
/// error tool result instead of running it (see
/// `unparsed_tool_arguments_are_not_executed` in `agent_loop_test.rs`).
#[tokio::test]
async fn truncated_tool_arguments_are_marked_unparsed_not_defaulted() {
    let server = MockServer::start().await;
    let body = format!(
        "{}{}{}",
        chunk(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"search","arguments":"{\"q\":"}}]}}]}"#
        ),
        chunk(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let message = run_stream(stream_config(&server.uri()))
        .await
        .expect("stream should complete");
    let Message::Assistant { content, .. } = &message else {
        panic!("expected assistant message");
    };
    let args = content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall {
                name, arguments, ..
            } if name == "search" => Some(arguments),
            _ => None,
        })
        .expect("the call still reaches the caller here");
    assert_ne!(
        *args,
        serde_json::json!({}),
        "truncated arguments must not degrade to an empty object — the tool would run \
         on its defaults"
    );
    assert_eq!(
        yoagent::provider::unparsed_tool_arguments(args),
        Some(r#"{"q":"#),
        "the raw text is kept under the unparsed marker so the loop refuses to run it"
    );
}

/// `finish_reason: "length"` mid-arguments — how truncated arguments arise in
/// practice (a transport cut without a finish_reason is already an error).
/// The turn must report `Length`, not be relabelled `ToolUse` just because a
/// tool call was open: `Length` is the signal a caller needs, and the loop
/// answers the call either way.
#[tokio::test]
async fn length_cut_mid_arguments_keeps_the_length_stop_reason() {
    let server = MockServer::start().await;
    let body = format!(
        "{}{}{}",
        chunk(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"a.txt\",\"content\":\"lo"}}]}}]}"#
        ),
        chunk(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#),
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let message = run_stream(stream_config(&server.uri()))
        .await
        .expect("a length stop is a completed response, not a transport error");
    let Message::Assistant {
        content,
        stop_reason,
        ..
    } = &message
    else {
        panic!("expected assistant message");
    };
    assert_eq!(
        *stop_reason,
        StopReason::Length,
        "an open tool call must not overwrite the Length stop reason"
    );
    let args = content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall { arguments, .. } => Some(arguments),
            _ => None,
        })
        .expect("the cut-off call still reaches the loop, which answers it");
    assert_eq!(
        yoagent::provider::unparsed_tool_arguments(args),
        Some(r#"{"path":"a.txt","content":"lo"#)
    );
}

/// A complete tool call still makes the turn `ToolUse`.
#[tokio::test]
async fn complete_tool_call_is_still_tool_use() {
    let server = MockServer::start().await;
    let body = format!(
        "{}{}{}",
        chunk(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"search","arguments":"{\"q\":\"x\"}"}}]}}]}"#
        ),
        chunk(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;

    let message = run_stream(stream_config(&server.uri())).await.unwrap();
    let Message::Assistant { stop_reason, .. } = &message else {
        panic!("expected assistant message");
    };
    assert_eq!(*stop_reason, StopReason::ToolUse);
}

/// `finish_reason: "content_filter"` is a safety cut: it must surface as
/// `Refusal` with an explanation, not as a normal `Stop` — and an open tool
/// call must not relabel it `ToolUse`.
#[tokio::test]
async fn content_filter_finish_reason_is_a_refusal() {
    for with_tool_call in [false, true] {
        let server = MockServer::start().await;
        let first = if with_tool_call {
            chunk(
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"search","arguments":"{\"q\":\"x\"}"}}]}}]}"#,
            )
        } else {
            chunk(r#"{"choices":[{"index":0,"delta":{"content":"partial"}}]}"#)
        };
        let body = format!(
            "{}{}{}",
            first,
            chunk(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]}"#),
            "data: [DONE]\n\n",
        );
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .mount(&server)
            .await;

        let message = run_stream(stream_config(&server.uri()))
            .await
            .expect("a filtered response is a completed response");
        let Message::Assistant {
            stop_reason,
            error_message,
            ..
        } = &message
        else {
            panic!("expected assistant message");
        };
        assert_eq!(
            *stop_reason,
            StopReason::Refusal,
            "tool call: {with_tool_call}"
        );
        assert!(
            error_message
                .as_deref()
                .is_some_and(|m| m.contains("content_filter")),
            "tool call: {with_tool_call}: {error_message:?}"
        );
    }
}

/// A model refusal streams as `delta.refusal` (openai-python
/// `ChoiceDelta.refusal`) and then `finish_reason: "stop"`. It is kept as the
/// turn's text, streamed as text deltas, reported as `Refusal` — not the
/// `Stop` the finish reason says, nor `ToolUse` beside a call — and
/// explained in `error_message` with the Responses path's wording.
#[tokio::test]
async fn delta_refusal_is_a_refusal_with_its_text() {
    const REFUSAL: &str = "I'm sorry, but I can't help with that.";
    for (with_tool_call, finish) in [(false, "stop"), (true, "tool_calls")] {
        let server = MockServer::start().await;
        let mut body = vec![
            chunk(
                r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":null,"refusal":"I'm sorry, "}}]}"#,
            ),
            chunk(r#"{"choices":[{"index":0,"delta":{"refusal":"but I can't help with that."}}]}"#),
        ];
        if with_tool_call {
            body.push(chunk(
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"search","arguments":"{}"}}]}}]}"#,
            ));
        }
        body.push(chunk(&format!(
            r#"{{"choices":[{{"index":0,"delta":{{}},"finish_reason":"{finish}"}}]}}"#
        )));
        body.push("data: [DONE]\n\n".into());
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.concat(), "text/event-stream"),
            )
            .mount(&server)
            .await;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let message = OpenAiCompatProvider
            .stream(stream_config(&server.uri()), tx, CancellationToken::new())
            .await
            .unwrap();
        let mut streamed = String::new();
        while let Ok(e) = rx.try_recv() {
            if let yoagent::provider::StreamEvent::TextDelta { delta, .. } = e {
                streamed.push_str(&delta);
            }
        }
        let Message::Assistant {
            content,
            stop_reason,
            error_message,
            ..
        } = &message
        else {
            panic!("expected assistant message");
        };
        assert_eq!(
            *stop_reason,
            StopReason::Refusal,
            "tool call: {with_tool_call}"
        );
        assert!(
            matches!(&content[0], Content::Text { text } if text == REFUSAL),
            "{content:?}"
        );
        assert_eq!(streamed, REFUSAL);
        assert_eq!(
            error_message.as_deref(),
            Some(format!("Request declined by the model (refusal): {REFUSAL}").as_str())
        );
    }
}

/// Positive control for the refusal test: the same stream with `content`
/// instead of `refusal` is an ordinary `Stop` with no error message.
#[tokio::test]
async fn delta_content_is_not_a_refusal() {
    let server = MockServer::start().await;
    let body = [
        chunk(
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":"Sure, ","refusal":null}}]}"#,
        ),
        chunk(r#"{"choices":[{"index":0,"delta":{"content":"here it is."}}]}"#),
        chunk(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#),
        "data: [DONE]\n\n".to_string(),
    ]
    .concat();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;
    let message = run_stream(stream_config(&server.uri())).await.unwrap();
    let Message::Assistant {
        content,
        stop_reason,
        error_message,
        ..
    } = &message
    else {
        panic!("expected assistant message");
    };
    assert_eq!(*stop_reason, StopReason::Stop);
    assert!(matches!(&content[0], Content::Text { text } if text == "Sure, here it is."));
    assert_eq!(*error_message, None);
}

async fn serve(body: String) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(body, "text/event-stream"),
        )
        .mount(&server)
        .await;
    server
}

/// A gateway's mid-stream failure (OpenRouter's shape: an `error` object
/// plus `finish_reason: "error"`) is an error, not a finished answer — it
/// used to parse as an empty chunk and end as `Ok` with the partial text.
#[tokio::test]
async fn a_mid_stream_error_object_is_an_error() {
    let server = serve(
        [
            chunk(r#"{"choices":[{"delta":{"content":"Partial"},"index":0}]}"#),
            chunk(
                r#"{"error":{"code":500,"message":"Provider disconnected"},"choices":[{"delta":{"content":""},"finish_reason":"error","index":0}]}"#,
            ),
            "data: [DONE]\n\n".into(),
        ]
        .concat(),
    )
    .await;
    let err = run_stream(stream_config(&server.uri()))
        .await
        .expect_err("a mid-stream error must not end as a finished answer");
    assert!(err.to_string().contains("Provider disconnected"), "{err}");
    assert!(!err.is_retryable());
}

/// A gateway error reported inside the stream (OpenRouter sends it as the
/// first chunk when the routed provider is down) is retried like the HTTP
/// status would be (#495).
#[tokio::test]
async fn a_mid_stream_gateway_error_is_retryable() {
    for code in [502, 504] {
        let server = serve(
            [
                chunk(&format!(
                    r#"{{"choices":[],"error":{{"code":{code},"message":"Provider returned error","metadata":{{"error_type":"provider_unavailable"}}}}}}"#
                )),
                "data: [DONE]\n\n".into(),
            ]
            .concat(),
        )
        .await;
        let err = run_stream(stream_config(&server.uri())).await.unwrap_err();
        assert!(err.is_retryable(), "{code}: {err:?}");
        assert!(err.to_string().contains("Provider returned error"), "{err}");
    }
}

/// A 502 or 504 answer is retried and keeps the proxy's text; a 500 is not.
#[tokio::test]
async fn gateway_statuses_are_retryable() {
    for (status, retried) in [(502, true), (504, true), (500, false)] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("retry-after", "0")
                    .set_body_string("upstream connect error"),
            )
            .mount(&server)
            .await;
        let err = run_stream(stream_config(&server.uri())).await.unwrap_err();
        assert_eq!(err.is_retryable(), retried, "{status}: {err:?}");
        let text = err.to_string();
        assert!(
            text.contains(&status.to_string()) && text.contains("upstream connect error"),
            "{text}"
        );
        // A proxy's `Retry-After: 0` must not replace the backoff.
        assert_eq!(err.retry_after(), None, "{status}: {err:?}");
    }
}

/// #495 end to end: one 502 in a run costs a retry, not the run.
#[tokio::test]
async fn a_gateway_error_is_retried_by_the_loop() {
    use yoagent::agent::Agent;
    use yoagent::retry::RetryConfig;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(502))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    let answer = [
        chunk(r#"{"choices":[{"delta":{"content":"Done."},"finish_reason":"stop","index":0}]}"#),
        "data: [DONE]\n\n".into(),
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(answer, "text/event-stream"))
        .with_priority(2)
        .mount(&server)
        .await;

    let mut mc = ModelConfig::minimax("MiniMax-M2.7", "MiniMax M2.7");
    mc.base_url = server.uri();
    let mut agent = Agent::from_config(mc)
        .with_api_key("test-key")
        .with_retry_config(RetryConfig {
            max_retries: 2,
            initial_delay_ms: 1,
            backoff_multiplier: 1.0,
            max_delay_ms: 5,
        });
    let mut events = agent.prompt("hi").await;
    let mut retries = 0;
    while let Some(event) = events.recv().await {
        if matches!(event, AgentEvent::ProviderRetry { .. }) {
            retries += 1;
        }
    }
    agent.finish().await;
    assert_eq!(retries, 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    let last = agent.messages().last().expect("a final message");
    assert!(
        matches!(
            last,
            AgentMessage::Llm(Message::Assistant { content, stop_reason: StopReason::Stop, .. })
                if matches!(&content[0], Content::Text { text } if text == "Done.")
        ),
        "{last:?}"
    );
}

/// Empty reasoning fields (some servers send `"reasoning_content": ""` on
/// every chunk) make no thinking block and no delta.
#[tokio::test]
async fn empty_reasoning_fields_make_no_thinking_block() {
    let server = serve(
        [
            chunk(
                r#"{"choices":[{"delta":{"content":"4","reasoning_content":"","reasoning":"","reasoning_details":[]},"finish_reason":"stop","index":0}]}"#,
            ),
            "data: [DONE]\n\n".into(),
        ]
        .concat(),
    )
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let message = OpenAiCompatProvider
        .stream(stream_config(&server.uri()), tx, CancellationToken::new())
        .await
        .unwrap();
    let Message::Assistant { content, .. } = &message else {
        panic!("expected an assistant message");
    };
    assert!(
        matches!(content.as_slice(), [Content::Text { text }] if text == "4"),
        "{content:?}"
    );
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(event, yoagent::provider::StreamEvent::ThinkingDelta { .. }),
            "an empty reasoning field sent a thinking delta"
        );
    }
}

/// Reasoning text is read from whichever field the server uses (#497), for
/// any preset, into one thinking block, and never twice when a server sends
/// it in two fields.
#[tokio::test]
async fn reasoning_is_read_from_every_field_a_server_uses() {
    let done = r#"{"choices":[{"delta":{"content":"4"},"finish_reason":"stop","index":0}]}"#;
    let cases = [
        // DeepSeek, Qwen.
        (
            r#"{"choices":[{"delta":{"reasoning_content":"Two "},"index":0}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"plus two."},"index":0}]}"#,
        ),
        // xAI; OpenRouter's string form.
        (
            r#"{"choices":[{"delta":{"reasoning":"Two "},"index":0}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"plus two."},"index":0}]}"#,
        ),
        // OpenRouter sends the string and the structured form together.
        (
            r#"{"choices":[{"delta":{"reasoning":"Two ","reasoning_details":[{"type":"reasoning.text","text":"Two ","index":0}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"plus two.","reasoning_details":[{"type":"reasoning.text","text":"plus two.","index":0}]},"index":0}]}"#,
        ),
        // The structured form alone; an entry without text is skipped.
        (
            r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":"xx"},{"type":"reasoning.text","text":"Two ","index":0}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"","reasoning_details":[{"type":"reasoning.text","text":"plus two.","index":0}]},"index":0}]}"#,
        ),
        // Several entries in one chunk, a summary among them, in order.
        (
            r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.summary","summary":"Two "},{"type":"reasoning.text","text":"plus "}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","text":"two."},{"type":"reasoning.text","text":7}]},"index":0}]}"#,
        ),
        // A `reasoning_details` of an unexpected shape does not cost the chunk.
        (
            r#"{"choices":[{"delta":{"reasoning":"Two ","reasoning_details":{"unexpected":true}},"index":0}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"plus two.","reasoning_details":"text"},"index":0}]}"#,
        ),
    ];
    for (first, second) in cases {
        let server = serve(
            [
                chunk(first),
                chunk(second),
                chunk(done),
                "data: [DONE]\n\n".into(),
            ]
            .concat(),
        )
        .await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let message = OpenAiCompatProvider
            .stream(stream_config(&server.uri()), tx, CancellationToken::new())
            .await
            .unwrap();
        let Message::Assistant { content, .. } = &message else {
            panic!("expected an assistant message");
        };
        assert_eq!(content.len(), 2, "{first}: {content:?}");
        assert!(
            matches!(&content[0], Content::Thinking { thinking, .. } if thinking == "Two plus two."),
            "{first}: {content:?}"
        );
        assert!(matches!(&content[1], Content::Text { text } if text == "4"));
        let mut streamed = String::new();
        while let Ok(event) = rx.try_recv() {
            if let yoagent::provider::StreamEvent::ThinkingDelta { delta, .. } = event {
                streamed.push_str(&delta);
            }
        }
        assert_eq!(streamed, "Two plus two.", "{first}");
    }
}

/// A structured rate limit inside the stream is retryable.
#[tokio::test]
async fn a_mid_stream_rate_limit_is_retryable() {
    let server = serve(
        [
            chunk(r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#),
            "data: [DONE]\n\n".into(),
        ]
        .concat(),
    )
    .await;
    let err = run_stream(stream_config(&server.uri())).await.unwrap_err();
    assert!(err.is_retryable(), "{err:?}");
}

/// `finish_reason: "error"` without an error object still fails the turn.
#[tokio::test]
async fn finish_reason_error_alone_is_an_error() {
    let server = serve(
        [
            chunk(r#"{"choices":[{"delta":{"content":"Part"},"index":0}]}"#),
            chunk(r#"{"choices":[{"delta":{},"finish_reason":"error","index":0}]}"#),
            "data: [DONE]\n\n".into(),
        ]
        .concat(),
    )
    .await;
    let err = run_stream(stream_config(&server.uri())).await.unwrap_err();
    assert!(err.to_string().contains("finish_reason"), "{err}");
}

/// A stream whose tool calls start at index 1 (some gateways count from 1)
/// produces only that call: the untouched slot before it is not emitted as a
/// call with no id and no name, which would break the next request.
#[tokio::test]
async fn a_tool_call_index_that_skips_a_slot_emits_no_empty_call() {
    let server = MockServer::start().await;
    let body = format!(
        "{}{}{}",
        chunk(
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_1","type":"function","function":{"name":"search","arguments":"{}"}}]}}]}"#
        ),
        chunk(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#),
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;
    let message = run_stream(stream_config(&server.uri()))
        .await
        .expect("stream should complete");
    let Message::Assistant { content, .. } = &message else {
        panic!("expected assistant message");
    };
    let calls: Vec<(&str, &str)> = content
        .iter()
        .filter_map(|c| match c {
            Content::ToolCall { id, name, .. } => Some((id.as_str(), name.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(calls, vec![("call_1", "search")]);
}

/// An OpenRouter config pointed at `base_url`, with one tool.
fn openrouter_config(base_url: &str, model: &str) -> StreamConfig {
    let mc = ModelConfig::openai_compat(
        base_url,
        model,
        "openrouter",
        yoagent::provider::OpenAiCompat::openrouter(),
    );
    let mut config = StreamConfig::new(model, "test-key");
    config.messages = vec![Message::user("What is the date?")];
    config.tools = vec![yoagent::provider::ToolDefinition {
        name: "get_date".into(),
        description: "Today's date".into(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
    }];
    config.model_config = Some(mc);
    config
}

/// The assistant message of the request a mock server received last.
async fn last_assistant_message(server: &MockServer) -> serde_json::Value {
    let requests = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .cloned()
        .expect("an assistant message")
}

/// OpenRouter (#514): a turn whose `reasoning_details` hold signed and
/// encrypted blocks is sent back with those blocks as received — streamed
/// fragments joined, order kept — on the next request with tools, and only
/// to the model they came from.
#[tokio::test]
async fn openrouter_sends_structured_reasoning_back_as_received() {
    let turn = [
        chunk(r#"{"choices":[{"delta":{"reasoning":"Need ","reasoning_details":[{"type":"reasoning.text","text":"Need ","signature":null,"id":"r1","format":"anthropic-claude-v1","index":0}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{"reasoning":"the date.","reasoning_details":[{"type":"reasoning.text","text":"the date.","index":0}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","signature":"sig-abc","index":0}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":"OPAQUE","id":"r2","index":1}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-1","function":{"name":"get_date","arguments":"{}"}}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls","index":0}]}"#),
        "data: [DONE]\n\n".into(),
    ]
    .concat();
    let server = serve(turn).await;
    let model = "anthropic/claude-test";
    let mut config = openrouter_config(&server.uri(), model);
    let first = run_stream(config.clone()).await.unwrap();
    let Message::Assistant { content, .. } = &first else {
        panic!("expected an assistant message");
    };
    // The text is shown once, as thinking; the call follows.
    assert!(
        matches!(&content[0], Content::Thinking { thinking, .. } if thinking == "Need the date."),
        "{content:?}"
    );
    assert!(
        matches!(&content[1], Content::ToolCall { .. }),
        "{content:?}"
    );

    config.messages.push(first.clone());
    config.messages.push(Message::ToolResult {
        tool_call_id: "call-1".into(),
        tool_name: "get_date".into(),
        content: vec![Content::Text {
            text: "2027-01-01".into(),
        }],
        is_error: false,
        timestamp: 0,
    });
    run_stream(config.clone()).await.unwrap();
    let sent = last_assistant_message(&server).await;
    assert_eq!(
        sent["reasoning_details"],
        serde_json::json!([
            {"type": "reasoning.text", "text": "Need the date.", "signature": "sig-abc",
             "id": "r1", "format": "anthropic-claude-v1", "index": 0},
            {"type": "reasoning.encrypted", "data": "OPAQUE", "id": "r2", "index": 1},
        ]),
        "{sent}"
    );
    // The blocks, not also a string.
    assert!(sent.get("reasoning_content").is_none(), "{sent}");
    assert!(sent.get("reasoning").is_none(), "{sent}");
    assert_eq!(sent["tool_calls"][0]["id"], "call-1");

    // Another model at the same endpoint: neither the blocks nor their text.
    let mut other = config.clone();
    other.model = "openai/gpt-test".into();
    other.model_config.as_mut().unwrap().id = "openai/gpt-test".into();
    run_stream(other).await.unwrap();
    let sent = last_assistant_message(&server).await;
    assert!(sent.get("reasoning_details").is_none(), "{sent}");
    assert!(sent.get("reasoning_content").is_none(), "{sent}");
    assert!(!sent.to_string().contains("OPAQUE"), "{sent}");

    // Without tools nothing is added.
    let mut no_tools = config.clone();
    no_tools.tools.clear();
    run_stream(no_tools).await.unwrap();
    let sent = last_assistant_message(&server).await;
    assert!(sent.get("reasoning_details").is_none(), "{sent}");
    assert!(!sent.to_string().contains("OPAQUE"), "{sent}");
}

/// OpenRouter (#514): plain reasoning text goes back as `reasoning_content`
/// on the next request with tools; a turn without reasoning sends no field.
#[tokio::test]
async fn openrouter_sends_plain_reasoning_back_as_a_string() {
    let with_reasoning = [
        chunk(r#"{"choices":[{"delta":{"reasoning":"Need ","reasoning_details":[{"type":"reasoning.text","text":"Need ","index":0}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{"reasoning":"the date.","reasoning_details":[{"type":"reasoning.text","text":"the date.","index":0}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{"content":"Let me check."},"finish_reason":"stop","index":0}]}"#),
        "data: [DONE]\n\n".into(),
    ]
    .concat();
    let server = serve(with_reasoning).await;
    let mut config = openrouter_config(&server.uri(), "deepseek/deepseek-test");
    let first = run_stream(config.clone()).await.unwrap();
    let Message::Assistant { content, .. } = &first else {
        panic!("expected an assistant message");
    };
    // Nothing a string cannot carry: no stored blocks.
    assert!(
        matches!(&content[0], Content::Thinking { thinking, redacted: None, .. } if thinking == "Need the date."),
        "{content:?}"
    );
    config.messages.push(first);
    config.messages.push(Message::user("Go on."));
    run_stream(config.clone()).await.unwrap();
    let sent = last_assistant_message(&server).await;
    assert_eq!(sent["reasoning_content"], "Need the date.", "{sent}");
    assert!(sent.get("reasoning_details").is_none(), "{sent}");

    // Without tools nothing is added.
    let mut no_tools = config.clone();
    no_tools.tools.clear();
    run_stream(no_tools).await.unwrap();
    let sent = last_assistant_message(&server).await;
    assert!(sent.get("reasoning_content").is_none(), "{sent}");

    // A turn without reasoning sends no field, not an empty one.
    let plain = [
        chunk(r#"{"choices":[{"delta":{"content":"Hello."},"finish_reason":"stop","index":0}]}"#),
        "data: [DONE]\n\n".into(),
    ]
    .concat();
    let server = serve(plain).await;
    let mut config = openrouter_config(&server.uri(), "deepseek/deepseek-test");
    let first = run_stream(config.clone()).await.unwrap();
    config.messages.push(first);
    config.messages.push(Message::user("Go on."));
    run_stream(config).await.unwrap();
    let sent = last_assistant_message(&server).await;
    assert!(sent.get("reasoning_content").is_none(), "{sent}");
    assert!(sent.get("reasoning_details").is_none(), "{sent}");
}

/// Encrypted reasoning streamed as `[REDACTED]` cannot be sent back: the
/// turn keeps no blocks.
#[tokio::test]
async fn openrouter_keeps_no_redacted_reasoning() {
    let turn = [
        chunk(r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":"[REDACTED]","index":0}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{"content":"Hello."},"finish_reason":"stop","index":0}]}"#),
        "data: [DONE]\n\n".into(),
    ]
    .concat();
    let server = serve(turn).await;
    let config = openrouter_config(&server.uri(), "anthropic/claude-test");
    let first = run_stream(config).await.unwrap();
    let Message::Assistant { content, .. } = &first else {
        panic!("expected an assistant message");
    };
    assert_eq!(content.len(), 1, "{content:?}");
    assert!(matches!(&content[0], Content::Text { text } if text == "Hello."));
}

/// A turn with encrypted reasoning only has no thinking block when its tool
/// call starts: the block that stores the reasoning goes after the call, so
/// the index the call's events carried stays the call's.
#[tokio::test]
async fn openrouter_stores_encrypted_only_reasoning_after_the_tool_calls() {
    let turn = [
        chunk(r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":"OPAQUE","index":0}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-1","function":{"name":"get_date","arguments":"{}"}}]},"index":0}]}"#),
        chunk(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls","index":0}]}"#),
        "data: [DONE]\n\n".into(),
    ]
    .concat();
    let server = serve(turn).await;
    let config = openrouter_config(&server.uri(), "anthropic/claude-test");
    let (tx, mut rx) = mpsc::unbounded_channel();
    let message = OpenAiCompatProvider
        .stream(config, tx, CancellationToken::new())
        .await
        .unwrap();
    let Message::Assistant { content, .. } = &message else {
        panic!("expected an assistant message");
    };
    assert!(
        matches!(&content[0], Content::ToolCall { .. }),
        "{content:?}"
    );
    assert!(
        matches!(&content[1], Content::Thinking { thinking, redacted: Some(_), .. } if thinking.is_empty()),
        "{content:?}"
    );
    let mut indexes = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            yoagent::provider::StreamEvent::ToolCallStart { content_index, .. }
            | yoagent::provider::StreamEvent::ToolCallEnd { content_index } => {
                indexes.push(content_index)
            }
            _ => {}
        }
    }
    assert!(
        !indexes.is_empty() && indexes.iter().all(|&i| i == 0),
        "{indexes:?}"
    );
}

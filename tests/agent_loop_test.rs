//! Tests for the core agent loop using MockProvider.

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use yoagent::agent_loop::{agent_loop, agent_loop_continue, AgentLoopConfig};
use yoagent::context::ExecutionLimits;
use yoagent::provider::mock::*;
use yoagent::provider::MockProvider;
use yoagent::*;

fn make_config(provider: MockProvider) -> AgentLoopConfig {
    let mut config = AgentLoopConfig::new(std::sync::Arc::new(provider), "mock");
    config.api_key = "test".into();
    config
}

fn collect_events(mut rx: mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    events
}

#[tokio::test]
async fn test_simple_text_response() {
    let provider = MockProvider::text("Hello, world!");
    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "You are helpful.".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("Hi"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    let events = collect_events(rx);

    // Should have: AgentStart, TurnStart, MessageStart(user), MessageEnd(user),
    //              MessageStart(assistant), MessageEnd(assistant), TurnEnd, AgentEnd
    let event_types: Vec<&str> = events
        .iter()
        .map(|e| match e {
            AgentEvent::AgentStart => "AgentStart",
            AgentEvent::AgentEnd { .. } => "AgentEnd",
            AgentEvent::TurnStart => "TurnStart",
            AgentEvent::TurnEnd { .. } => "TurnEnd",
            AgentEvent::MessageStart { .. } => "MessageStart",
            AgentEvent::MessageEnd { .. } => "MessageEnd",
            AgentEvent::MessageUpdate { .. } => "MessageUpdate",
            AgentEvent::ToolExecutionStart { .. } => "ToolExecStart",
            AgentEvent::ToolExecutionUpdate { .. } => "ToolExecUpdate",
            AgentEvent::ToolExecutionEnd { .. } => "ToolExecEnd",
            AgentEvent::ProgressMessage { .. } => "ProgressMessage",
            AgentEvent::InputRejected { .. } => "InputRejected",
            _ => "Unknown",
        })
        .collect();

    assert!(event_types.contains(&"AgentStart"));
    assert!(event_types.contains(&"AgentEnd"));
    assert!(event_types.contains(&"TurnStart"));
    assert!(event_types.contains(&"TurnEnd"));

    // new_messages should contain user prompt + assistant response
    assert_eq!(new_messages.len(), 2);
    assert_eq!(new_messages[0].role(), "user");
    assert_eq!(new_messages[1].role(), "assistant");

    // Context should have both messages
    assert_eq!(context.messages.len(), 2);
}

#[tokio::test]
async fn test_tool_call_and_response() {
    // Mock: first call returns tool use, second returns text
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "test.txt"}),
        }]),
        MockResponse::Text("The file contains: hello".into()),
    ]);

    // Define a simple tool
    struct ReadFileTool;

    #[async_trait::async_trait]
    impl AgentTool for ReadFileTool {
        fn name(&self) -> &str {
            "read_file"
        }
        fn label(&self) -> &str {
            "Read File"
        }
        fn description(&self) -> &str {
            "Read a file"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"}
                }
            })
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                content: vec![Content::Text {
                    text: "hello".into(),
                }],
                details: serde_json::Value::Null,
            })
        }
    }

    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "You are helpful.".into(),
        messages: Vec::new(),
        tools: vec![Box::new(ReadFileTool)],
    };

    let prompt = AgentMessage::Llm(Message::user("Read test.txt"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    let events = collect_events(rx);

    let event_types: Vec<&str> = events
        .iter()
        .map(|e| match e {
            AgentEvent::AgentStart => "AgentStart",
            AgentEvent::AgentEnd { .. } => "AgentEnd",
            AgentEvent::TurnStart => "TurnStart",
            AgentEvent::TurnEnd { .. } => "TurnEnd",
            AgentEvent::MessageStart { .. } => "MessageStart",
            AgentEvent::MessageEnd { .. } => "MessageEnd",
            AgentEvent::MessageUpdate { .. } => "MessageUpdate",
            AgentEvent::ToolExecutionStart { .. } => "ToolExecStart",
            AgentEvent::ToolExecutionUpdate { .. } => "ToolExecUpdate",
            AgentEvent::ToolExecutionEnd { .. } => "ToolExecEnd",
            AgentEvent::ProgressMessage { .. } => "ProgressMessage",
            AgentEvent::InputRejected { .. } => "InputRejected",
            _ => "Unknown",
        })
        .collect();

    // Should have tool execution events
    assert!(event_types.contains(&"ToolExecStart"));
    assert!(event_types.contains(&"ToolExecEnd"));

    // Messages: user, assistant(tool_call), toolResult, assistant(text)
    assert_eq!(new_messages.len(), 4);
    assert_eq!(new_messages[0].role(), "user");
    assert_eq!(new_messages[1].role(), "assistant");
    assert_eq!(new_messages[2].role(), "toolResult");
    assert_eq!(new_messages[3].role(), "assistant");
}

#[tokio::test]
async fn test_abort_cancels_loop() {
    // Provider that returns text — but we cancel before it runs
    let provider = MockProvider::text("Should not appear");
    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("Hi"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    // Cancel immediately
    cancel.cancel();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // The prompt is added before the loop checks cancellation; nothing ran,
    // so no cancel marker follows it.
    assert_eq!(new_messages.len(), 1, "{new_messages:?}");
    assert_eq!(new_messages[0].role(), "user");
}

#[tokio::test]
async fn test_continue_from_tool_result() {
    let provider = MockProvider::text("Done processing.");
    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: vec![
            AgentMessage::Llm(Message::user("do something")),
            // The assistant turn that *made* the call. Without it the
            // tool_result answers nothing, which is a history no provider
            // accepts — and which therefore cannot arise in production, so
            // asserting resume behaviour on it proved nothing about the real
            // path. MockProvider now rejects it.
            AgentMessage::Llm(Message::assistant(
                vec![Content::tool_call(
                    "tc-1",
                    "test_tool",
                    serde_json::json!({}),
                )],
                StopReason::ToolUse,
                "mock",
                "mock",
                Usage::default(),
            )),
            AgentMessage::Llm(Message::ToolResult {
                tool_call_id: "tc-1".into(),
                tool_name: "test_tool".into(),
                content: vec![Content::Text {
                    text: "result".into(),
                }],
                is_error: false,
                timestamp: 0,
            }),
        ],
        tools: Vec::new(),
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop_continue(&mut context, &config, tx, cancel).await;

    assert!(!new_messages.is_empty());
    assert_eq!(new_messages[0].role(), "assistant");
}

#[tokio::test]
async fn test_tool_error_is_reported() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "failing_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("Tool failed, sorry.".into()),
    ]);

    struct FailingTool;

    #[async_trait::async_trait]
    impl AgentTool for FailingTool {
        fn name(&self) -> &str {
            "failing_tool"
        }
        fn label(&self) -> &str {
            "Failing Tool"
        }
        fn description(&self) -> &str {
            "Always fails"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Err(ToolError::Failed("Something went wrong".into()))
        }
    }

    let config = make_config(provider);
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(FailingTool)],
    };

    let prompt = AgentMessage::Llm(Message::user("Use the tool"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    let events = collect_events(rx);

    // Tool error should be reported
    let tool_end_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolExecutionEnd { is_error: true, .. }))
        .collect();
    assert_eq!(tool_end_events.len(), 1);

    // Should still get a final assistant response
    assert_eq!(new_messages.last().unwrap().role(), "assistant");
}

#[tokio::test]
async fn test_unknown_tool_reports_error() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "nonexistent".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("I couldn't find that tool.".into()),
    ]);

    let config = make_config(provider);
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(), // No tools registered
    };

    let prompt = AgentMessage::Llm(Message::user("Use nonexistent tool"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let _new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    let events = collect_events(rx);
    let tool_errors: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolExecutionEnd { is_error: true, .. }))
        .collect();
    assert_eq!(tool_errors.len(), 1);
}

// ---------------------------------------------------------------------------
// Parallel tool execution tests
// ---------------------------------------------------------------------------

/// A tool that records execution timestamps to verify parallelism.
struct TimedTool {
    name: String,
    delay_ms: u64,
}

#[async_trait::async_trait]
impl AgentTool for TimedTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn label(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "Timed tool"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
        Ok(ToolResult {
            content: vec![Content::Text {
                text: format!("done:{}", self.name),
            }],
            details: serde_json::Value::Null,
        })
    }
}

// Paused clock: the tools' sleeps advance virtual time, so the elapsed
// times below are exact and a busy CI runner cannot fail them.
#[tokio::test(start_paused = true)]
async fn test_parallel_tool_execution_faster_than_sequential() {
    // 3 tools each taking 50ms. Sequential = 150ms+, Parallel = ~50ms.
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![
            MockToolCall {
                provider_metadata: None,
                name: "tool_a".into(),
                arguments: serde_json::json!({}),
            },
            MockToolCall {
                provider_metadata: None,
                name: "tool_b".into(),
                arguments: serde_json::json!({}),
            },
            MockToolCall {
                provider_metadata: None,
                name: "tool_c".into(),
                arguments: serde_json::json!({}),
            },
        ]),
        MockResponse::Text("All done.".into()),
    ]);

    let mut config = make_config(provider);
    config.tool_execution = ToolExecutionStrategy::Parallel;

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![
            Box::new(TimedTool {
                name: "tool_a".into(),
                delay_ms: 50,
            }),
            Box::new(TimedTool {
                name: "tool_b".into(),
                delay_ms: 50,
            }),
            Box::new(TimedTool {
                name: "tool_c".into(),
                delay_ms: 50,
            }),
        ],
    };

    let prompt = AgentMessage::Llm(Message::user("Run all tools"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let start = tokio::time::Instant::now();
    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let elapsed = start.elapsed();

    let events = collect_events(rx);

    // All 3 tool results should be present
    let tool_results: Vec<_> = new_messages
        .iter()
        .filter(|m| m.role() == "toolResult")
        .collect();
    assert_eq!(tool_results.len(), 3);

    // One 50ms wait for all three, not 150ms
    assert!(
        (50..100).contains(&elapsed.as_millis()),
        "Parallel execution took {}ms, expected 50-100ms",
        elapsed.as_millis()
    );

    // Should have 3 ToolExecutionStart and 3 ToolExecutionEnd events
    let starts = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolExecutionStart { .. }))
        .count();
    let ends = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolExecutionEnd { .. }))
        .count();
    assert_eq!(starts, 3);
    assert_eq!(ends, 3);
}

// Paused clock: the tools' sleeps advance virtual time, so the elapsed
// times below are exact and a busy CI runner cannot fail them.
#[tokio::test(start_paused = true)]
async fn test_sequential_tool_execution_is_slower() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![
            MockToolCall {
                provider_metadata: None,
                name: "tool_a".into(),
                arguments: serde_json::json!({}),
            },
            MockToolCall {
                provider_metadata: None,
                name: "tool_b".into(),
                arguments: serde_json::json!({}),
            },
        ]),
        MockResponse::Text("Done.".into()),
    ]);

    let mut config = make_config(provider);
    config.tool_execution = ToolExecutionStrategy::Sequential;

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![
            Box::new(TimedTool {
                name: "tool_a".into(),
                delay_ms: 50,
            }),
            Box::new(TimedTool {
                name: "tool_b".into(),
                delay_ms: 50,
            }),
        ],
    };

    let prompt = AgentMessage::Llm(Message::user("Run tools"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let start = tokio::time::Instant::now();
    let _new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let elapsed = start.elapsed();

    // Sequential: 2 × 50ms
    assert!(
        (100..150).contains(&elapsed.as_millis()),
        "Sequential execution took {}ms, expected 100-150ms",
        elapsed.as_millis()
    );
}

// Paused clock: the tools' sleeps advance virtual time, so the elapsed
// times below are exact and a busy CI runner cannot fail them.
#[tokio::test(start_paused = true)]
async fn test_batched_tool_execution() {
    // 4 tools, batch size 2: two batches of 2
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![
            MockToolCall {
                provider_metadata: None,
                name: "tool_a".into(),
                arguments: serde_json::json!({}),
            },
            MockToolCall {
                provider_metadata: None,
                name: "tool_b".into(),
                arguments: serde_json::json!({}),
            },
            MockToolCall {
                provider_metadata: None,
                name: "tool_c".into(),
                arguments: serde_json::json!({}),
            },
            MockToolCall {
                provider_metadata: None,
                name: "tool_d".into(),
                arguments: serde_json::json!({}),
            },
        ]),
        MockResponse::Text("All done.".into()),
    ]);

    let mut config = make_config(provider);
    config.tool_execution = ToolExecutionStrategy::Batched { size: 2 };

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![
            Box::new(TimedTool {
                name: "tool_a".into(),
                delay_ms: 50,
            }),
            Box::new(TimedTool {
                name: "tool_b".into(),
                delay_ms: 50,
            }),
            Box::new(TimedTool {
                name: "tool_c".into(),
                delay_ms: 50,
            }),
            Box::new(TimedTool {
                name: "tool_d".into(),
                delay_ms: 50,
            }),
        ],
    };

    let prompt = AgentMessage::Llm(Message::user("Run all tools"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let start = tokio::time::Instant::now();
    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let elapsed = start.elapsed();

    let _events = collect_events(rx);

    // All 4 results present
    let tool_results: Vec<_> = new_messages
        .iter()
        .filter(|m| m.role() == "toolResult")
        .collect();
    assert_eq!(tool_results.len(), 4);

    // 2 batches × 50ms = ~100ms (not 200ms sequential, not 50ms full parallel)
    assert!(
        (100..150).contains(&elapsed.as_millis()),
        "Batched execution took {}ms, expected 100-150ms",
        elapsed.as_millis()
    );
}

// ---------------------------------------------------------------------------
// Streaming tool output (on_update callback) tests
// ---------------------------------------------------------------------------

/// A tool that emits progress updates via on_update callback.
struct ProgressTool;

#[async_trait::async_trait]
impl AgentTool for ProgressTool {
    fn name(&self) -> &str {
        "progress_tool"
    }
    fn label(&self) -> &str {
        "Progress"
    }
    fn description(&self) -> &str {
        "A tool that streams progress"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({})
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        for i in 1..=3 {
            if let Some(ref cb) = ctx.on_update {
                cb(ToolResult {
                    content: vec![Content::Text {
                        text: format!("step {}/3", i),
                    }],
                    details: serde_json::Value::Null,
                });
            }
        }
        Ok(ToolResult {
            content: vec![Content::Text {
                text: "done".into(),
            }],
            details: serde_json::Value::Null,
        })
    }
}

#[tokio::test]
async fn test_tool_execution_update_events_emitted() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "progress_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("All done.".into()),
    ]);

    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(ProgressTool)],
    };

    let prompt = AgentMessage::Llm(Message::user("go"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    let events = collect_events(rx);

    let updates: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionUpdate { partial_result, .. } => {
                if let Some(Content::Text { text }) = partial_result.content.first() {
                    Some(text.clone())
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();

    assert_eq!(updates, vec!["step 1/3", "step 2/3", "step 3/3"]);
}

// ---------------------------------------------------------------------------
// Retry with backoff tests
// ---------------------------------------------------------------------------

/// A provider that fails N times with a given error, then delegates to a MockProvider.
struct FailThenSucceedProvider {
    fail_count: std::sync::atomic::AtomicUsize,
    max_failures: usize,
    error: ProviderError,
    inner: MockProvider,
}

use yoagent::provider::{ProviderError, StreamConfig, StreamEvent, StreamProvider};

struct UsageProvider {
    usage: Usage,
    calls: std::sync::atomic::AtomicUsize,
}

/// Records completed provider calls so tests can observe when the next turn
/// starts without depending on wall-clock scheduling.
struct NotifyingProvider {
    inner: MockProvider,
    calls: mpsc::UnboundedSender<()>,
}

#[async_trait::async_trait]
impl StreamProvider for NotifyingProvider {
    async fn stream(
        &self,
        config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Message, ProviderError> {
        let result = self.inner.stream(config, tx, cancel).await;
        self.calls.send(()).expect("the test still observes calls");
        result
    }
}

#[async_trait::async_trait]
impl StreamProvider for UsageProvider {
    async fn stream(
        &self,
        _config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<yoagent::Message, ProviderError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        let message = Message::assistant(
            vec![Content::Text {
                text: "usage response".into(),
            }],
            StopReason::Stop,
            "usage-test",
            "usage-test",
            self.usage.clone(),
        );

        let _ = tx.send(StreamEvent::Start);
        let _ = tx.send(StreamEvent::Done {
            message: message.clone(),
        });
        Ok(message)
    }
}

#[tokio::test]
async fn turn_delay_is_skipped_first_then_applied_between_turns() {
    tokio::time::pause();

    let (call_tx, mut call_rx) = mpsc::unbounded_channel();
    let mut config = make_config(MockProvider::text("unused"));
    config.provider = std::sync::Arc::new(NotifyingProvider {
        inner: MockProvider::new(vec![
            MockResponse::Text("first".into()),
            MockResponse::Text("second".into()),
        ]),
        calls: call_tx,
    });
    config.turn_delay = Some(std::time::Duration::from_secs(5));

    let follow_up_used = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let follow_up_used_clone = follow_up_used.clone();
    config.get_follow_up_messages = Some(Box::new(move || {
        if !follow_up_used_clone.swap(true, std::sync::atomic::Ordering::SeqCst) {
            vec![AgentMessage::Llm(Message::user("follow up"))]
        } else {
            Vec::new()
        }
    }));

    let started = tokio::time::Instant::now();
    let task = tokio::spawn(async move {
        let mut context = AgentContext {
            system_prompt: "test".into(),
            messages: Vec::new(),
            tools: Vec::new(),
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        agent_loop(
            vec![AgentMessage::Llm(Message::user("start"))],
            &mut context,
            &config,
            tx,
            CancellationToken::new(),
        )
        .await;
    });

    call_rx
        .recv()
        .await
        .expect("the first turn starts immediately");
    // The paused clock auto-advances while every task is idle, so a delay
    // before the first turn would still let the call arrive: what shows it is
    // the clock having moved.
    assert_eq!(
        started.elapsed(),
        std::time::Duration::ZERO,
        "the first turn must not wait for the delay"
    );
    // Let the completed first turn reach the inter-turn sleep before moving
    // the paused clock. Otherwise the test could advance before the sleep is
    // registered and accidentally test task scheduling instead of the delay.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        call_rx.try_recv().is_err(),
        "the follow-up call must not start before the delay"
    );

    tokio::time::advance(std::time::Duration::from_secs(4)).await;
    tokio::task::yield_now().await;
    assert!(
        call_rx.try_recv().is_err(),
        "the follow-up call must still be waiting after four seconds"
    );

    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    call_rx
        .recv()
        .await
        .expect("the follow-up call starts after five seconds");
    task.await.expect("the agent loop completes");
}

struct EmbeddedErrorProvider;

#[async_trait::async_trait]
impl StreamProvider for EmbeddedErrorProvider {
    async fn stream(
        &self,
        _config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Message, ProviderError> {
        let message = Message::assistant(
            Vec::new(),
            StopReason::Error,
            "error-model",
            "error-provider",
            Usage::default(),
        )
        .with_error_message("embedded failure");
        tx.send(StreamEvent::Error {
            message: message.clone(),
        })
        .expect("the forwarder is still listening");
        Ok(message)
    }
}

#[tokio::test]
async fn embedded_stream_error_emits_balanced_start_and_end_events() {
    let mut config = make_config(MockProvider::text("unused"));
    config.provider = std::sync::Arc::new(EmbeddedErrorProvider);
    config.retry_config = yoagent::RetryConfig::none();

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    let events = collect_events(rx);
    let error_start_count = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                AgentEvent::MessageStart {
                    message: AgentMessage::Llm(Message::Assistant {
                        stop_reason: StopReason::Error,
                        error_message: Some(message),
                        ..
                    })
                } if message == "embedded failure"
            )
        })
        .count();
    let error_end_count = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                AgentEvent::MessageEnd {
                    message: AgentMessage::Llm(Message::Assistant {
                        stop_reason: StopReason::Error,
                        error_message: Some(message),
                        ..
                    })
                } if message == "embedded failure"
            )
        })
        .count();

    assert_eq!(error_start_count, 1, "an embedded error needs one start");
    assert_eq!(error_end_count, 1, "an embedded error needs one end");
}

#[tokio::test]
async fn test_execution_limit_counts_cached_tokens() {
    let provider = std::sync::Arc::new(UsageProvider {
        usage: Usage {
            input: 1,
            output: 1,
            cache_read: 99,
            cache_write: 0,
            total_tokens: 101,
        },
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let provider_for_config: std::sync::Arc<dyn StreamProvider> = provider.clone();

    let mut config = AgentLoopConfig::new(provider_for_config, "usage-test");
    config.api_key = "test".into();
    config.get_follow_up_messages = Some(Box::new(|| {
        vec![AgentMessage::Llm(Message::user("follow up"))]
    }));
    config.execution_limits = Some(
        ExecutionLimits::default()
            .with_max_turns(50)
            .with_max_total_tokens(100)
            .with_max_duration(std::time::Duration::from_secs(60)),
    );

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        cancel,
    )
    .await;

    assert_eq!(
        provider.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "cached prompt tokens should trip the limit before a second provider call"
    );
    assert!(new_messages.iter().any(|msg| {
        matches!(
            msg,
            AgentMessage::Llm(Message::User { content, .. })
                if content.iter().any(|c| matches!(
                    c,
                    Content::Text { text } if text.contains("[Agent stopped: Max tokens reached")
                ))
        )
    }));
}

/// The same 101-token prompt every turn: under `TokenAccounting::Growth`
/// the conversation does not grow, so only `max_turns` stops the run, while
/// the default counts each resent prompt and stops it at the token cap.
async fn turns_until_stopped(accounting: TokenAccounting) -> (usize, String) {
    let provider = std::sync::Arc::new(UsageProvider {
        usage: Usage {
            input: 1,
            output: 1,
            cache_read: 99,
            cache_write: 0,
            total_tokens: 101,
        },
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let stop = run_until_stopped(provider.clone(), accounting, 5, 250).await;
    (
        provider.calls.load(std::sync::atomic::Ordering::SeqCst),
        stop,
    )
}

/// Runs on follow-ups until a limit stops the run; returns the stop marker.
async fn run_until_stopped(
    provider_for_config: std::sync::Arc<dyn StreamProvider>,
    accounting: TokenAccounting,
    max_turns: usize,
    max_total_tokens: usize,
) -> String {
    let mut config = AgentLoopConfig::new(provider_for_config, "usage-test");
    config.api_key = "test".into();
    config.get_follow_up_messages = Some(Box::new(|| {
        vec![AgentMessage::Llm(Message::user("follow up"))]
    }));
    config.execution_limits = Some(
        ExecutionLimits::default()
            .with_max_turns(max_turns)
            .with_max_total_tokens(max_total_tokens)
            .with_token_accounting(accounting),
    );

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let new_messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    let stop = new_messages
        .iter()
        .find_map(|msg| match msg {
            AgentMessage::Llm(Message::User { content, .. }) => {
                content.iter().find_map(|c| match c {
                    Content::Text { text } if text.starts_with("[Agent stopped:") => {
                        Some(text.clone())
                    }
                    _ => None,
                })
            }
            _ => None,
        })
        .expect("the run is stopped by a limit");
    stop
}

/// A conversation that grows 500 tokens a turn (cached history), with a
/// 100-token answer each turn.
struct GrowingUsageProvider {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl StreamProvider for GrowingUsageProvider {
    async fn stream(
        &self,
        _config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<yoagent::Message, ProviderError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) as u64;
        let usage = Usage {
            input: 1,
            output: 100,
            cache_read: 1_000 + 500 * n,
            cache_write: 0,
            total_tokens: 1_101 + 500 * n,
        };
        let message = Message::assistant(
            vec![Content::Text {
                text: "growing".into(),
            }],
            StopReason::Stop,
            "usage-test",
            "usage-test",
            usage,
        );
        let _ = tx.send(StreamEvent::Start);
        let _ = tx.send(StreamEvent::Done {
            message: message.clone(),
        });
        Ok(message)
    }
}

#[tokio::test]
async fn growth_accounting_stops_a_growing_conversation_at_the_cap() {
    let provider = std::sync::Arc::new(GrowingUsageProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let stop = run_until_stopped(provider.clone(), TokenAccounting::Growth, 10, 1_600).await;
    // The first turn adds its 100-token answer (the 1,001-token prompt is the
    // baseline), each later one its 500 tokens of growth: 100, 600, 1,100,
    // 1,600. Counting every prompt would stop after two turns.
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert!(stop.contains("Max tokens reached (1600/1600)"), "{stop}");
}

#[tokio::test]
async fn processed_accounting_stops_at_the_token_cap() {
    let (calls, stop) = turns_until_stopped(TokenAccounting::Processed).await;
    // 101 + 101 + 101 >= 250 after the third turn.
    assert_eq!(calls, 3);
    assert!(stop.contains("Max tokens reached (303/250)"), "{stop}");
}

#[tokio::test]
async fn growth_accounting_lets_a_conversation_that_does_not_grow_run_on() {
    let (calls, stop) = turns_until_stopped(TokenAccounting::Growth).await;
    assert_eq!(calls, 5);
    assert!(stop.contains("Max turns reached (5/5)"), "{stop}");
}

#[async_trait::async_trait]
impl StreamProvider for FailThenSucceedProvider {
    async fn stream(
        &self,
        config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<yoagent::Message, ProviderError> {
        let attempt = self
            .fail_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if attempt < self.max_failures {
            return Err(match &self.error {
                ProviderError::RateLimited { retry_after_ms } => ProviderError::RateLimited {
                    retry_after_ms: *retry_after_ms,
                },
                ProviderError::Network(msg) => ProviderError::Network(msg.clone()),
                ProviderError::Auth(msg) => ProviderError::Auth(msg.clone()),
                other => ProviderError::Other(other.to_string()),
            });
        }
        self.inner.stream(config, tx, cancel).await
    }
}

#[tokio::test]
async fn test_retry_on_rate_limit_succeeds() {
    let provider: std::sync::Arc<FailThenSucceedProvider> =
        std::sync::Arc::new(FailThenSucceedProvider {
            fail_count: std::sync::atomic::AtomicUsize::new(0),
            max_failures: 2,
            error: ProviderError::RateLimited {
                retry_after_ms: Some(10), // 10ms for fast tests
            },
            inner: MockProvider::text("Success after retries"),
        });

    let mut config = AgentLoopConfig::new(provider.clone(), "mock");
    config.api_key = "test".into();
    config.retry_config = yoagent::RetryConfig {
        max_retries: 3,
        initial_delay_ms: 10,
        backoff_multiplier: 2.0,
        max_delay_ms: 100,
    };

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("hi"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // Should have succeeded after 2 failures + 1 success
    assert_eq!(new_messages.len(), 2); // user + assistant
    let events = collect_events(rx);
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::AgentEnd { .. })));

    // Verify the provider was called 3 times (2 failures + 1 success)
    assert_eq!(
        provider
            .fail_count
            .load(std::sync::atomic::Ordering::SeqCst),
        3
    );
}

#[tokio::test]
async fn test_retry_exhausted_returns_error() {
    let provider: std::sync::Arc<FailThenSucceedProvider> =
        std::sync::Arc::new(FailThenSucceedProvider {
            fail_count: std::sync::atomic::AtomicUsize::new(0),
            max_failures: 10, // more failures than retries
            error: ProviderError::Network("connection reset".into()),
            inner: MockProvider::text("never reached"),
        });

    let mut config = AgentLoopConfig::new(provider.clone(), "mock");
    config.api_key = "test".into();
    config.retry_config = yoagent::RetryConfig {
        max_retries: 2,
        initial_delay_ms: 10,
        backoff_multiplier: 2.0,
        max_delay_ms: 100,
    };

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("hi"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // Should have an error message (StopReason::Error)
    let last = new_messages.last().unwrap();
    if let AgentMessage::Llm(Message::Assistant {
        stop_reason,
        error_message,
        ..
    }) = last
    {
        assert_eq!(*stop_reason, StopReason::Error);
        assert!(error_message.as_ref().unwrap().contains("connection reset"));
    } else {
        panic!("Expected error assistant message");
    }

    // 1 initial + 2 retries = 3 attempts
    assert_eq!(
        provider
            .fail_count
            .load(std::sync::atomic::Ordering::SeqCst),
        3
    );
}

#[tokio::test]
async fn test_no_retry_on_auth_error() {
    let provider: std::sync::Arc<FailThenSucceedProvider> =
        std::sync::Arc::new(FailThenSucceedProvider {
            fail_count: std::sync::atomic::AtomicUsize::new(0),
            max_failures: 1,
            error: ProviderError::Auth("invalid key".into()),
            inner: MockProvider::text("never reached"),
        });

    // default RetryConfig (3 retries); auth errors are not retried
    let mut config = AgentLoopConfig::new(provider.clone(), "mock");
    config.api_key = "test".into();

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("hi"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // Should have been called exactly once — no retries for auth errors
    assert_eq!(
        provider
            .fail_count
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn test_retry_none_disables_retries() {
    let provider: std::sync::Arc<FailThenSucceedProvider> =
        std::sync::Arc::new(FailThenSucceedProvider {
            fail_count: std::sync::atomic::AtomicUsize::new(0),
            max_failures: 1,
            error: ProviderError::RateLimited {
                retry_after_ms: None,
            },
            inner: MockProvider::text("never reached"),
        });

    let mut config = AgentLoopConfig::new(provider.clone(), "mock");
    config.api_key = "test".into();
    config.retry_config = yoagent::RetryConfig::none(); // disabled

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("hi"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // Only 1 attempt — no retries
    assert_eq!(
        provider
            .fail_count
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

// ---------------------------------------------------------------------------
// Event streaming bug fix test
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_message_update_events_emitted_during_streaming() {
    // This test verifies the fix for: text deltas not emitted because
    // partial_message was None when deltas arrived (MessageStart was only
    // emitted on Done, after all deltas had already been processed).
    let provider = MockProvider::text("Hello, world!");
    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("hi"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    let events = collect_events(rx);

    // Collect MessageUpdate text deltas
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageUpdate {
                delta: StreamDelta::Text { delta },
                ..
            } => Some(delta.clone()),
            _ => None,
        })
        .collect();

    // Should have at least one text delta with "Hello, world!"
    assert!(
        !deltas.is_empty(),
        "Expected MessageUpdate events with text deltas, got none"
    );
    let full_text: String = deltas.into_iter().collect();
    assert_eq!(full_text, "Hello, world!");

    // Verify event ordering: MessageStart before MessageUpdate before MessageEnd
    let event_types: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageStart { .. } => Some("Start"),
            AgentEvent::MessageUpdate { .. } => Some("Update"),
            AgentEvent::MessageEnd { .. } => Some("End"),
            _ => None,
        })
        .collect();

    // Should be: Start (user), End (user), Start (assistant), Update(s), End (assistant)
    // Find the assistant sequence
    let assistant_start = event_types.iter().rposition(|&e| e == "Start").unwrap();
    let assistant_end = event_types.iter().rposition(|&e| e == "End").unwrap();

    // All Updates should be between the last Start and last End
    for (i, &et) in event_types.iter().enumerate() {
        if et == "Update" {
            assert!(
                i > assistant_start && i < assistant_end,
                "MessageUpdate at index {} should be between MessageStart ({}) and MessageEnd ({})",
                i,
                assistant_start,
                assistant_end
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Lifecycle callback tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_before_turn_can_abort() {
    // Provider with 5 text responses, but before_turn aborts after 2 turns.
    // We need tool calls to keep the loop going for multiple turns.
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "progress_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "progress_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        // These should never be reached
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "progress_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("Final".into()),
    ]);

    let turn_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let turn_count_clone = turn_count.clone();

    let mut config = make_config(provider);
    config.before_turn = Some(std::sync::Arc::new(move |_msgs, _turn| {
        let count = turn_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        count < 2 // Allow turns 0 and 1, abort on turn 2
    }));

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(ProgressTool)],
    };

    let prompt = AgentMessage::Llm(Message::user("go"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // before_turn was called 3 times (allowed 0, allowed 1, rejected 2)
    assert_eq!(turn_count.load(std::sync::atomic::Ordering::SeqCst), 3);

    // Only 2 assistant messages should be produced
    let assistant_count = new_messages
        .iter()
        .filter(|m| m.role() == "assistant")
        .count();
    assert_eq!(assistant_count, 2);
}

#[tokio::test]
async fn test_after_turn_receives_messages() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "progress_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("Done.".into()),
    ]);

    let message_counts: std::sync::Arc<std::sync::Mutex<Vec<usize>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let counts_clone = message_counts.clone();

    let mut config = make_config(provider);
    config.after_turn = Some(std::sync::Arc::new(move |msgs, _usage| {
        counts_clone.lock().unwrap().push(msgs.len());
    }));

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(ProgressTool)],
    };

    let prompt = AgentMessage::Llm(Message::user("go"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    let counts = message_counts.lock().unwrap();
    // after_turn called twice (one per LLM response)
    assert_eq!(counts.len(), 2);
    // Message count should increase between calls
    assert!(counts[1] > counts[0], "counts: {:?}", *counts);
}

#[tokio::test]
async fn test_on_error_fires_on_provider_error() {
    let provider = FailThenSucceedProvider {
        fail_count: std::sync::atomic::AtomicUsize::new(0),
        max_failures: 10, // more failures than retries
        error: ProviderError::Network("connection reset".into()),
        inner: MockProvider::text("never reached"),
    };

    let error_msgs: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let error_msgs_clone = error_msgs.clone();

    let mut config = AgentLoopConfig::new(std::sync::Arc::new(provider), "mock");
    config.api_key = "test".into();
    config.retry_config = yoagent::RetryConfig::none();
    config.on_error = Some(std::sync::Arc::new(move |err| {
        error_msgs_clone.lock().unwrap().push(err.to_string());
    }));

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("hi"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    let errors = error_msgs.lock().unwrap();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("connection reset"), "got: {}", errors[0]);
}

#[tokio::test]
async fn test_callbacks_are_optional() {
    // Verify the loop works fine with all callbacks set to None (same as before)
    let provider = MockProvider::text("Hello!");
    let config = make_config(provider);
    // make_config already sets all callbacks to None

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("Hi"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let events = collect_events(rx);

    assert_eq!(new_messages.len(), 2);
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::AgentEnd { .. })));
}

// ---------------------------------------------------------------------------
// ProgressMessage tests (Addition 1)
// ---------------------------------------------------------------------------

/// A tool that calls on_progress to emit user-facing progress messages.
struct ProgressMessageTool;

#[async_trait::async_trait]
impl AgentTool for ProgressMessageTool {
    fn name(&self) -> &str {
        "progress_msg_tool"
    }
    fn label(&self) -> &str {
        "ProgressMsg"
    }
    fn description(&self) -> &str {
        "Emits progress messages"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        if let Some(ref progress) = ctx.on_progress {
            progress("Working...".into());
        }
        Ok(ToolResult {
            content: vec![Content::Text {
                text: "done".into(),
            }],
            details: serde_json::Value::Null,
        })
    }
}

#[tokio::test]
async fn test_progress_message_event_emitted() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "progress_msg_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("ok".into()),
    ]);
    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(ProgressMessageTool)],
    };

    let prompt = AgentMessage::Llm(Message::user("go"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let events = collect_events(rx);

    let progress_msgs: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ProgressMessage {
                tool_call_id,
                tool_name,
                text,
            } => Some((tool_call_id.clone(), tool_name.clone(), text.clone())),
            _ => None,
        })
        .collect();

    assert_eq!(progress_msgs.len(), 1);
    assert_eq!(progress_msgs[0].1, "progress_msg_tool");
    assert_eq!(progress_msgs[0].2, "Working...");
}

/// A tool that does NOT call on_progress — should cause no panics, no events.
struct SilentTool;

#[async_trait::async_trait]
impl AgentTool for SilentTool {
    fn name(&self) -> &str {
        "silent_tool"
    }
    fn label(&self) -> &str {
        "Silent"
    }
    fn description(&self) -> &str {
        "Does not call progress"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        // Intentionally ignores on_progress
        Ok(ToolResult {
            content: vec![Content::Text {
                text: "quiet".into(),
            }],
            details: serde_json::Value::Null,
        })
    }
}

#[tokio::test]
async fn test_tool_ignoring_progress_no_panic() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "silent_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("ok".into()),
    ]);
    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(SilentTool)],
    };

    let prompt = AgentMessage::Llm(Message::user("go"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let events = collect_events(rx);

    // No ProgressMessage events
    let progress_count = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ProgressMessage { .. }))
        .count();
    assert_eq!(progress_count, 0);
}

/// Steering collected after a tool batch must survive until the next turn.
///
/// The callback is intentionally empty at run start, returns a message after
/// the tool completes, then becomes empty again. This distinguishes the
/// post-tool result from the ordinary next-turn poll.
#[tokio::test]
async fn steering_queued_after_tool_execution_reaches_the_next_turn() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "silent_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("done".into()),
    ]);
    let mut config = make_config(provider);
    let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let polls_clone = polls.clone();
    config.get_steering_messages = Some(Box::new(move || {
        if polls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            vec![AgentMessage::Llm(Message::user("interrupt"))]
        } else {
            Vec::new()
        }
    }));

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(SilentTool)],
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let new_messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    assert!(
        new_messages.iter().any(|message| {
            matches!(
                message,
                AgentMessage::Llm(Message::User { content, .. })
                    if content.iter().any(|content| matches!(
                        content,
                        Content::Text { text } if text == "interrupt"
                    ))
            )
        }),
        "steering returned after tool execution must be injected into the next turn"
    );
}

/// Steering or a follow-up the loop has taken from its queue is kept in the
/// history when the run is cancelled before the next turn: the message is no
/// longer in its queue, so dropping it would lose it.
#[tokio::test]
async fn messages_taken_from_the_queues_survive_a_cancel() {
    fn has_user_text(messages: &[AgentMessage], want: &str) -> bool {
        messages.iter().any(|message| {
            matches!(
                message,
                AgentMessage::Llm(Message::User { content, .. })
                    if content.iter().any(|c| matches!(c, Content::Text { text } if text == want))
            )
        })
    }

    // Steering taken after a tool, with the cancel landing at that moment.
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "silent_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("never reached".into()),
    ]);
    let mut config = make_config(provider);
    let cancel = CancellationToken::new();
    let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (polls_clone, cancel_clone) = (polls.clone(), cancel.clone());
    config.get_steering_messages = Some(Box::new(move || {
        if polls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            cancel_clone.cancel();
            vec![AgentMessage::Llm(Message::user("steer"))]
        } else {
            Vec::new()
        }
    }));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(SilentTool)],
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let new_messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        cancel,
    )
    .await;
    assert!(has_user_text(&new_messages, "steer"), "{new_messages:?}");
    assert!(has_user_text(&context.messages, "steer"));
    // Before the cancel marker, which stays last.
    let is_marker = |m: &AgentMessage| {
        has_user_text(
            std::slice::from_ref(m),
            yoagent::agent_loop::CANCELLED_MARKER,
        )
    };
    let steer_at = new_messages
        .iter()
        .position(|m| has_user_text(std::slice::from_ref(m), "steer"))
        .unwrap();
    assert!(is_marker(new_messages.last().unwrap()), "{new_messages:?}");
    assert!(steer_at < new_messages.len() - 1);

    // A follow-up taken as the agent would stop, with the cancel landing then.
    let provider = MockProvider::new(vec![
        MockResponse::Text("first answer".into()),
        MockResponse::Text("never reached".into()),
    ]);
    let mut config = make_config(provider);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let taken = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    config.get_follow_up_messages = Some(Box::new(move || {
        if taken.swap(true, std::sync::atomic::Ordering::SeqCst) {
            Vec::new()
        } else {
            cancel_clone.cancel();
            vec![AgentMessage::Llm(Message::user("follow up"))]
        }
    }));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let new_messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        cancel,
    )
    .await;
    assert!(
        has_user_text(&new_messages, "follow up"),
        "{new_messages:?}"
    );
    // The cancel marker still comes last.
    assert!(is_marker(new_messages.last().unwrap()), "{new_messages:?}");
}

/// `Batched { size: 0 }` runs as size 1, and a steer after the first batch
/// skips only the calls that did not run: one result per call, never a second
/// "skipped" one for a call that already ran (the skip count multiplied by 0).
#[tokio::test]
async fn batched_size_zero_skips_only_what_did_not_run() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![
            MockToolCall {
                provider_metadata: None,
                name: "silent_tool".into(),
                arguments: serde_json::json!({}),
            },
            MockToolCall {
                provider_metadata: None,
                name: "silent_tool".into(),
                arguments: serde_json::json!({}),
            },
        ]),
        MockResponse::Text("done".into()),
    ]);
    let mut config = make_config(provider);
    config.tool_execution = ToolExecutionStrategy::Batched { size: 0 };
    let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let polls_clone = polls.clone();
    config.get_steering_messages = Some(Box::new(move || {
        if polls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            vec![AgentMessage::Llm(Message::user("steer"))]
        } else {
            Vec::new()
        }
    }));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(SilentTool)],
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let new_messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let ids: Vec<&str> = new_messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Llm(Message::ToolResult { tool_call_id, .. }) => {
                Some(tool_call_id.as_str())
            }
            _ => None,
        })
        .collect();
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(ids.len(), 2, "one result per call: {ids:?}");
    assert_eq!(unique.len(), 2, "{ids:?}");
}

/// Two parallel tools both emit progress — events are distinguishable by tool_call_id.
struct NamedProgressTool {
    tool_name: String,
}

#[async_trait::async_trait]
impl AgentTool for NamedProgressTool {
    fn name(&self) -> &str {
        &self.tool_name
    }
    fn label(&self) -> &str {
        &self.tool_name
    }
    fn description(&self) -> &str {
        "Named progress tool"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        if let Some(ref progress) = ctx.on_progress {
            progress(format!("progress from {}", self.tool_name));
        }
        Ok(ToolResult {
            content: vec![Content::Text {
                text: format!("done:{}", self.tool_name),
            }],
            details: serde_json::Value::Null,
        })
    }
}

#[tokio::test]
async fn test_parallel_tools_progress_distinguishable() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![
            MockToolCall {
                provider_metadata: None,
                name: "pa".into(),
                arguments: serde_json::json!({}),
            },
            MockToolCall {
                provider_metadata: None,
                name: "pb".into(),
                arguments: serde_json::json!({}),
            },
        ]),
        MockResponse::Text("done".into()),
    ]);
    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![
            Box::new(NamedProgressTool {
                tool_name: "pa".into(),
            }),
            Box::new(NamedProgressTool {
                tool_name: "pb".into(),
            }),
        ],
    };

    let prompt = AgentMessage::Llm(Message::user("go"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let events = collect_events(rx);

    let progress_msgs: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ProgressMessage {
                tool_name, text, ..
            } => Some((tool_name.clone(), text.clone())),
            _ => None,
        })
        .collect();

    assert_eq!(progress_msgs.len(), 2);
    let names: Vec<&str> = progress_msgs.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"pa"));
    assert!(names.contains(&"pb"));
}

#[tokio::test]
async fn test_on_update_still_works_after_refactor() {
    // Existing ProgressTool uses on_update (not on_progress) — ensure it still works.
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "progress_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("ok".into()),
    ]);
    let config = make_config(provider);

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(ProgressTool)],
    };

    let prompt = AgentMessage::Llm(Message::user("go"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let events = collect_events(rx);

    let updates: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionUpdate { partial_result, .. } => {
                if let Some(Content::Text { text }) = partial_result.content.first() {
                    Some(text.clone())
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();

    assert_eq!(updates, vec!["step 1/3", "step 2/3", "step 3/3"]);
}

// ---------------------------------------------------------------------------
// InputFilter tests (Addition 2)
// ---------------------------------------------------------------------------

use std::sync::Arc;

struct PassFilter;
impl InputFilter for PassFilter {
    fn filter(&self, _text: &str) -> FilterResult {
        FilterResult::Pass
    }
}

struct WarnFilter {
    warning: String,
}
impl InputFilter for WarnFilter {
    fn filter(&self, _text: &str) -> FilterResult {
        FilterResult::Warn(self.warning.clone())
    }
}

struct RejectFilter {
    reason: String,
}
impl InputFilter for RejectFilter {
    fn filter(&self, _text: &str) -> FilterResult {
        FilterResult::Reject(self.reason.clone())
    }
}

#[tokio::test]
async fn test_filter_pass_message_goes_through() {
    let provider = MockProvider::text("Hello!");
    let mut config = make_config(provider);
    config.input_filters = vec![Arc::new(PassFilter)];

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("Hi"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let events = collect_events(rx);

    // Message went through normally
    assert_eq!(new_messages.len(), 2); // user + assistant
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::AgentEnd { .. })));
}

#[tokio::test]
async fn test_filter_warn_injects_warning_message() {
    let provider = MockProvider::text("Got it.");
    let mut config = make_config(provider);
    config.input_filters = vec![Arc::new(WarnFilter {
        warning: "danger".into(),
    })];

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("Hi"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // user (with appended warning) + assistant = 2
    assert_eq!(new_messages.len(), 2);
    // The warning should be appended to the user message's content
    if let AgentMessage::Llm(Message::User { content, .. }) = &new_messages[0] {
        assert_eq!(content.len(), 2, "expected original text + warning");
        let warning = match &content[1] {
            Content::Text { text } => text.as_str(),
            _ => panic!("expected text"),
        };
        assert!(warning.contains("[Warning: danger]"), "got: {}", warning);
    } else {
        panic!("Expected user message at index 0");
    }
}

#[tokio::test]
async fn test_filter_reject_returns_empty() {
    let provider = MockProvider::text("Should not reach");
    let mut config = make_config(provider);
    config.input_filters = vec![Arc::new(RejectFilter {
        reason: "blocked".into(),
    })];

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("Bad input"));
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;
    let events = collect_events(rx);

    // Rejected — empty messages returned
    assert!(new_messages.is_empty());
    // Context should NOT contain the rejected prompt
    assert!(
        context.messages.is_empty(),
        "Rejected prompts should not leak into context, got {} messages",
        context.messages.len()
    );
    // InputRejected event should carry the reason
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::InputRejected { reason } if reason == "blocked")));
    // AgentStart + InputRejected + AgentEnd
    assert!(events.iter().any(|e| matches!(e, AgentEvent::AgentStart)));
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::AgentEnd { messages, .. } if messages.is_empty())));
}

#[tokio::test]
async fn test_filter_chain_first_reject_wins() {
    let provider = MockProvider::text("Should not reach");
    let call_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

    struct CountingRejectFilter {
        counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl InputFilter for CountingRejectFilter {
        fn filter(&self, _text: &str) -> FilterResult {
            self.counter
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            FilterResult::Reject("first rejects".into())
        }
    }

    struct NeverCalledFilter {
        counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl InputFilter for NeverCalledFilter {
        fn filter(&self, _text: &str) -> FilterResult {
            self.counter
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            FilterResult::Pass
        }
    }

    let count2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let mut config = make_config(provider);
    config.input_filters = vec![
        Arc::new(CountingRejectFilter {
            counter: call_count.clone(),
        }),
        Arc::new(NeverCalledFilter {
            counter: count2.clone(),
        }),
    ];

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("Bad"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    assert!(new_messages.is_empty());
    // First filter was called
    assert_eq!(call_count.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Second filter was NOT called (first reject short-circuits)
    assert_eq!(count2.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_filter_multiple_warns_accumulate() {
    let provider = MockProvider::text("Got warnings.");
    let mut config = make_config(provider);
    config.input_filters = vec![
        Arc::new(WarnFilter {
            warning: "warn1".into(),
        }),
        Arc::new(WarnFilter {
            warning: "warn2".into(),
        }),
    ];

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::user("Hi"));
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // user (with appended warnings) + assistant = 2
    assert_eq!(new_messages.len(), 2);
    if let AgentMessage::Llm(Message::User { content, .. }) = &new_messages[0] {
        // Original text + appended warning block
        assert!(content.len() >= 2, "expected original text + warning");
        let warning = match content.last().unwrap() {
            Content::Text { text } => text.as_str(),
            _ => panic!("expected text"),
        };
        assert!(warning.contains("[Warning: warn1]"), "got: {}", warning);
        assert!(warning.contains("[Warning: warn2]"), "got: {}", warning);
    } else {
        panic!("Expected user message");
    }
}

#[tokio::test]
async fn test_filter_non_text_content_only_text_extracted() {
    // User message with Image content — filter should receive only text portions
    let provider = MockProvider::text("Ok");

    let call_text = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let call_text_clone = call_text.clone();

    struct CapturingFilter {
        captured: std::sync::Arc<std::sync::Mutex<String>>,
    }
    impl InputFilter for CapturingFilter {
        fn filter(&self, text: &str) -> FilterResult {
            *self.captured.lock().unwrap() = text.to_string();
            FilterResult::Pass
        }
    }

    let mut config = make_config(provider);
    config.input_filters = vec![Arc::new(CapturingFilter {
        captured: call_text_clone,
    })];

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };

    let prompt = AgentMessage::Llm(Message::User {
        content: vec![
            Content::Text {
                text: "Check this image".into(),
            },
            Content::Image {
                data: "base64data".into(),
                mime_type: "image/png".into(),
            },
        ],
        timestamp: 0,
    });
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    let captured = call_text.lock().unwrap();
    // Filter should have received only the text portion
    assert_eq!(*captured, "Check this image");
}

// ---------------------------------------------------------------------------
// CompactionStrategy tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_default_compaction_matches_compact_messages() {
    use yoagent::context::{compact_messages, ContextConfig, DefaultCompaction};
    use yoagent::CompactionStrategy;

    let mut messages = Vec::new();
    for i in 0..100 {
        messages.push(AgentMessage::Llm(Message::user(format!(
            "Message {} {}",
            i,
            "x".repeat(200)
        ))));
    }

    let config = ContextConfig {
        max_context_tokens: 500,
        system_prompt_tokens: 100,
        keep_recent: 5,
        keep_first: 2,
        tool_output_max_lines: 20,
        ..Default::default()
    };

    let result_direct = compact_messages(messages.clone(), &config);
    let result_trait = DefaultCompaction.compact(messages, &config);

    // Compare lengths and structure, not deep equality — Level 3 compaction
    // inserts marker messages with now_ms() timestamps that differ between calls.
    assert_eq!(result_direct.len(), result_trait.len());
    assert!(
        result_direct.len() < 100,
        "compaction should have reduced messages"
    );
    assert!(
        result_direct.len() >= 2,
        "should keep at least keep_first messages"
    );
}

#[tokio::test]
async fn test_custom_compaction_strategy_is_called() {
    use yoagent::context::ContextConfig;
    use yoagent::CompactionStrategy;

    /// A custom strategy that prepends a marker message, then delegates
    /// to the default compaction.
    struct MarkerCompaction;

    impl CompactionStrategy for MarkerCompaction {
        fn compact(
            &self,
            messages: Vec<AgentMessage>,
            _config: &ContextConfig,
        ) -> Vec<AgentMessage> {
            let mut result = vec![AgentMessage::Llm(Message::user("[compacted]"))];
            // Keep only the last message to prove we ran
            if let Some(last) = messages.last() {
                result.push(last.clone());
            }
            result
        }
    }

    // Provider returns a simple text response
    let provider = MockProvider::text("Got it.");

    let mut config = AgentLoopConfig::new(std::sync::Arc::new(provider), "test");
    config.api_key = "test".into();
    config.context_config = Some(ContextConfig {
        max_context_tokens: 10, // Tiny budget to force compaction
        system_prompt_tokens: 0,
        keep_recent: 1,
        keep_first: 1,
        tool_output_max_lines: 10,
        ..Default::default()
    });
    config.compaction_strategy = Some(std::sync::Arc::new(MarkerCompaction));
    config.retry_config = yoagent::RetryConfig::none();

    let prompt = AgentMessage::Llm(Message::user("Hello"));
    let mut context = AgentContext {
        system_prompt: String::new(),
        messages: vec![],
        tools: vec![],
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // The custom strategy should have inserted "[compacted]" as the first message
    assert!(
        context.messages.iter().any(|m| {
            if let AgentMessage::Llm(Message::User { content, .. }) = m {
                content
                    .iter()
                    .any(|c| matches!(c, Content::Text { text } if text == "[compacted]"))
            } else {
                false
            }
        }),
        "Custom compaction marker not found in context: {:?}",
        context
            .messages
            .iter()
            .filter_map(|m| {
                if let AgentMessage::Llm(Message::User { content, .. }) = m {
                    Some(content)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn test_none_compaction_strategy_uses_default() {
    use yoagent::context::ContextConfig;

    // Provider returns a simple text response
    let provider = MockProvider::text("Got it.");

    // no compaction_strategy: falls back to DefaultCompaction
    let mut config = AgentLoopConfig::new(std::sync::Arc::new(provider), "test");
    config.api_key = "test".into();
    config.context_config = Some(ContextConfig {
        max_context_tokens: 10, // Tiny budget to force compaction
        system_prompt_tokens: 0,
        keep_recent: 1,
        keep_first: 1,
        tool_output_max_lines: 10,
        ..Default::default()
    });
    config.retry_config = yoagent::RetryConfig::none();

    let prompt = AgentMessage::Llm(Message::user("Hello"));
    let mut context = AgentContext {
        system_prompt: String::new(),
        messages: vec![],
        tools: vec![],
    };

    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    // Should not panic — DefaultCompaction handles everything
    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // Agent should have produced at least the user message + assistant response
    assert!(
        !new_messages.is_empty(),
        "Agent should have produced messages"
    );
}

/// Tool calls with provider_metadata (e.g. Gemini thought signatures)
/// must still be executed by the agent loop.
#[tokio::test]
async fn test_tool_call_with_provider_metadata_executes() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            name: "echo_tool".into(),
            arguments: serde_json::json!({"text": "hello"}),
            provider_metadata: Some(serde_json::json!({"thought_signature": "SIG_DATA"})),
        }]),
        MockResponse::Text("done".into()),
    ]);

    struct EchoTool;

    #[async_trait::async_trait]
    impl AgentTool for EchoTool {
        fn name(&self) -> &str {
            "echo_tool"
        }
        fn label(&self) -> &str {
            "Echo"
        }
        fn description(&self) -> &str {
            "Echoes input"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {"text": {"type": "string"}}})
        }
        async fn execute(
            &self,
            params: serde_json::Value,
            _ctx: ToolContext,
        ) -> Result<ToolResult, ToolError> {
            let text = params["text"].as_str().unwrap_or("").to_string();
            Ok(ToolResult {
                content: vec![Content::Text { text }],
                details: serde_json::Value::Null,
            })
        }
    }

    let config = make_config(provider);
    let mut context = AgentContext {
        system_prompt: String::new(),
        messages: Vec::new(),
        tools: vec![Box::new(EchoTool)],
    };

    let prompt = AgentMessage::Llm(Message::user("echo hello"));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    let new_messages = agent_loop(vec![prompt], &mut context, &config, tx, cancel).await;

    // Tool should have been executed despite provider_metadata being Some
    let mut got_tool_start = false;
    let mut got_tool_end = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::ToolExecutionStart { tool_name, .. } => {
                assert_eq!(tool_name, "echo_tool");
                got_tool_start = true;
            }
            AgentEvent::ToolExecutionEnd { .. } => {
                got_tool_end = true;
            }
            _ => {}
        }
    }
    assert!(got_tool_start, "Tool should have been executed");
    assert!(got_tool_end, "Tool execution should have completed");

    // Should have: user, assistant (tool call), tool result, assistant (final)
    assert!(
        new_messages.len() >= 4,
        "Expected at least 4 messages, got {}",
        new_messages.len()
    );

    // Verify tool result contains echoed text
    let has_tool_result = new_messages.iter().any(|m| {
        if let AgentMessage::Llm(Message::ToolResult { content, .. }) = m {
            content
                .iter()
                .any(|c| matches!(c, Content::Text { text } if text == "hello"))
        } else {
            false
        }
    });
    assert!(has_tool_result, "Tool result should contain 'hello'");
}

// ---------------------------------------------------------------------------
// Budget calibration: measured overhead (system prompt, tool schemas, estimate
// shortfall) is subtracted from the compaction budget once real usage arrives
// ---------------------------------------------------------------------------

/// Records the ContextConfig each compact call receives; never modifies
/// messages, so the loop's behavior is otherwise unaffected.
struct RecordingCompaction {
    calls: std::sync::Mutex<Vec<(usize, usize, f32)>>, // (max_context_tokens, system_prompt_tokens, target_ratio)
}

impl yoagent::CompactionStrategy for RecordingCompaction {
    fn compact(
        &self,
        messages: Vec<AgentMessage>,
        config: &yoagent::context::ContextConfig,
    ) -> Vec<AgentMessage> {
        self.calls.lock().unwrap().push((
            config.max_context_tokens,
            config.system_prompt_tokens,
            config.compact_target_ratio,
        ));
        messages
    }
}

fn calibration_config(
    provider: std::sync::Arc<dyn StreamProvider>,
    strategy: std::sync::Arc<RecordingCompaction>,
    max_context_tokens: usize,
) -> AgentLoopConfig {
    let mut config = AgentLoopConfig::new(provider, "usage-test");
    config.api_key = "test".into();
    config.get_follow_up_messages = Some(Box::new(|| {
        vec![AgentMessage::Llm(Message::user("follow up"))]
    }));
    config.context_config = Some(yoagent::context::ContextConfig {
        max_context_tokens,
        system_prompt_tokens: 500,
        keep_recent: 1,
        keep_first: 1,
        tool_output_max_lines: 10,
        ..Default::default()
    });
    config.compaction_strategy = Some(strategy);
    config.execution_limits = Some(
        ExecutionLimits::default()
            .with_max_turns(2)
            .with_max_total_tokens(1_000_000)
            .with_max_duration(std::time::Duration::from_secs(60)),
    );
    config.retry_config = yoagent::RetryConfig::none();
    config
}

async fn run_calibration_loop(max_context_tokens: usize) -> Vec<(usize, usize, f32)> {
    // Real usage (5010 tokens) dwarfs the char-based estimate of the tiny
    // messages, so the measured overhead is ~5000 tokens.
    let provider = std::sync::Arc::new(UsageProvider {
        usage: Usage {
            input: 5000,
            output: 10,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 5010,
        },
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let strategy = std::sync::Arc::new(RecordingCompaction {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let config = calibration_config(provider, strategy.clone(), max_context_tokens);

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    let calls = strategy.calls.lock().unwrap().clone();
    calls
}

#[tokio::test]
async fn test_calibration_subtracts_measured_overhead() {
    let calls = run_calibration_loop(8000).await;
    assert!(calls.len() >= 2, "expected 2 turns, got {:?}", calls);

    // Turn 1: no real usage yet — config passes through unchanged.
    assert_eq!(calls[0], (8000, 500, 0.7));

    // Turn 2: usage anchored at ~5010 vs a tiny estimate, so ~5000 tokens of
    // overhead are subtracted and the static reserve is zeroed (the measured
    // overhead already includes the real system prompt).
    let (max, reserve, ratio) = calls[1];
    assert_eq!(reserve, 0);
    assert_eq!(ratio, 0.7);
    assert!(
        (2500..=3500).contains(&max),
        "expected ~3000 calibrated budget, got {}",
        max
    );
}

#[tokio::test]
async fn test_calibration_floor_prevents_budget_collapse() {
    // Overhead (~5000) exceeds the whole budget (4000). Without the floor the
    // budget would hit 0 and compaction would wipe the conversation; the
    // calibrated budget must never drop below 10% of the configured one.
    let calls = run_calibration_loop(4000).await;
    assert!(calls.len() >= 2, "expected 2 turns, got {:?}", calls);
    assert_eq!(calls[0], (4000, 500, 0.7));
    assert_eq!(calls[1], (400, 0, 0.3));
}

#[tokio::test]
async fn compaction_headroom_ratio_reaches_the_strategy() {
    let provider = std::sync::Arc::new(UsageProvider {
        usage: Usage {
            input: 5000,
            output: 10,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 5010,
        },
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let strategy = std::sync::Arc::new(RecordingCompaction {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let mut config = calibration_config(provider, strategy.clone(), 800);
    let context_config = config
        .context_config
        .as_mut()
        .expect("calibration config has context settings");
    context_config.compact_target_ratio = 0.95;
    context_config.compact_headroom_turns = Some(30);
    config.get_follow_up_messages = Some(Box::new(|| {
        vec![AgentMessage::Llm(Message::user("x".repeat(4000)))]
    }));

    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    let calls = strategy.calls.lock().unwrap().clone();
    assert!(
        calls.len() >= 2,
        "expected two compaction calls, got {calls:?}"
    );
    assert_eq!(calls[0].2, 0.95, "the configured ratio is used initially");
    assert!(
        calls[1].2 < 0.95,
        "measured growth must adapt the ratio before compaction: {calls:?}"
    );
}

// ---------------------------------------------------------------------------
// Tool output capped on append (prefix-cache stability)
// ---------------------------------------------------------------------------

struct BigOutputTool;

#[async_trait::async_trait]
impl AgentTool for BigOutputTool {
    fn name(&self) -> &str {
        "big_output"
    }
    fn label(&self) -> &str {
        "Big output"
    }
    fn description(&self) -> &str {
        "Returns a long output"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let text = (0..500)
            .map(|i| format!("line {}", i))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolResult {
            content: vec![Content::Text { text }],
            details: serde_json::Value::Null,
        })
    }
}

fn tool_then_text() -> MockProvider {
    MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "big_output".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("done".into()),
    ])
}

async fn run_with_context_config(
    config: Option<yoagent::context::ContextConfig>,
) -> (Vec<AgentMessage>, Vec<AgentEvent>) {
    let mut loop_config = make_config(tool_then_text());
    loop_config.context_config = config;

    let mut context = AgentContext {
        system_prompt: String::new(),
        messages: Vec::new(),
        tools: vec![Box::new(BigOutputTool)],
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &loop_config,
        tx,
        cancel,
    )
    .await;

    (context.messages, collect_events(rx))
}

fn tool_result_lines(messages: &[AgentMessage]) -> usize {
    messages
        .iter()
        .find_map(|m| match m {
            AgentMessage::Llm(Message::ToolResult { content, .. }) => match content.first() {
                Some(Content::Text { text }) => Some(text.lines().count()),
                _ => None,
            },
            _ => None,
        })
        .expect("expected a tool result in context")
}

#[tokio::test]
async fn tool_output_is_capped_on_append_when_enabled() {
    let (messages, events) = run_with_context_config(Some(yoagent::context::ContextConfig {
        // Budget far above the output: without on-append capping nothing is
        // truncated, which is exactly the history compaction later rewrites.
        max_context_tokens: 1_000_000,
        system_prompt_tokens: 0,
        tool_output_max_lines: 25,
        truncate_tool_output_on_append: true,
        ..Default::default()
    }))
    .await;

    assert_eq!(tool_result_lines(&messages), 25);

    // The event stream still carries the untruncated output — the cap is a
    // context concern, not a tool-result one.
    let full = events.iter().any(|e| match e {
        AgentEvent::ToolExecutionEnd { result, .. } => match result.content.first() {
            Some(Content::Text { text }) => text.lines().count() == 500,
            _ => false,
        },
        _ => false,
    });
    assert!(full, "ToolExecutionEnd should carry the untruncated output");
}

#[tokio::test]
async fn tool_output_is_capped_on_append_by_default() {
    let (messages, _) = run_with_context_config(Some(yoagent::context::ContextConfig {
        max_context_tokens: 1_000_000,
        system_prompt_tokens: 0,
        tool_output_max_lines: 25,
        ..Default::default()
    }))
    .await;

    assert_eq!(
        tool_result_lines(&messages),
        25,
        "on-append capping is the default"
    );
}

#[tokio::test]
async fn on_append_capping_can_be_turned_off() {
    let (messages, _) = run_with_context_config(Some(yoagent::context::ContextConfig {
        max_context_tokens: 1_000_000,
        system_prompt_tokens: 0,
        tool_output_max_lines: 25,
        truncate_tool_output_on_append: false,
        ..Default::default()
    }))
    .await;

    assert_eq!(tool_result_lines(&messages), 500);
}

#[tokio::test]
async fn per_tool_override_exempts_a_tool_from_capping() {
    // A tool that head+tail would damage opts out by name rather than by
    // disabling capping for everything.
    let mut overrides = std::collections::HashMap::new();
    overrides.insert("big_output".to_string(), usize::MAX);

    let (messages, _) = run_with_context_config(Some(yoagent::context::ContextConfig {
        max_context_tokens: 1_000_000,
        system_prompt_tokens: 0,
        tool_output_max_lines: 25,
        tool_output_max_lines_overrides: overrides,
        ..Default::default()
    }))
    .await;

    assert_eq!(tool_result_lines(&messages), 500);
}

#[tokio::test]
async fn tool_output_is_untouched_without_a_context_config() {
    let (messages, _) = run_with_context_config(None).await;
    assert_eq!(tool_result_lines(&messages), 500);
}

// ---------------------------------------------------------------------------
// Session rollup on AgentEnd (issue #124)
// ---------------------------------------------------------------------------

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Usage {
    Usage {
        input,
        output,
        cache_read,
        cache_write,
        total_tokens: input + output + cache_read + cache_write,
    }
}

fn agent_end_stats(events: &[AgentEvent]) -> SessionStats {
    events
        .iter()
        .find_map(|e| match e {
            AgentEvent::AgentEnd { stats, .. } => Some(stats.clone()),
            _ => None,
        })
        .expect("AgentEnd must be emitted")
}

/// Distinct usage per turn, so a rollup that copies the last turn instead of
/// summing cannot pass.
#[tokio::test]
async fn agent_end_carries_a_summed_session_rollup() {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "silent_tool".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::TextWithUsage("done".into(), usage(7, 70, 700, 7000)),
    ]);

    // The first turn's usage rides on the tool-call response, which
    // MockProvider reports as Usage::default() — so this asserts the loop sums
    // whatever each turn reported, zeros included.
    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![Box::new(SilentTool)],
        system_prompt: String::new(),
    };
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &make_config(provider),
        tx,
        CancellationToken::new(),
    )
    .await;

    let stats = agent_end_stats(&collect_events(rx));
    assert_eq!(stats.turns, 2, "two LLM turns: tool call, then text");
    assert_eq!(stats.usage.input, 7);
    assert_eq!(stats.usage.output, 70);
    assert_eq!(stats.usage.cache_read, 700);
    assert_eq!(stats.usage.cache_write, 7000);

    // 700 / (7 + 700 + 7000) — cache_write counts against the rate, because
    // those are prompt tokens the provider processed and billed.
    let expected = 700.0 / 7707.0;
    assert!(
        (stats.cache_hit_rate() - expected).abs() < 1e-9,
        "hit rate {} != {expected}",
        stats.cache_hit_rate()
    );
}

/// Three turns with different usage each: proves accumulation, not overwrite.
#[tokio::test]
async fn rollup_accumulates_across_every_turn() {
    let provider = MockProvider::new(vec![
        MockResponse::TextWithUsage("a".into(), usage(1, 2, 3, 4)),
        MockResponse::TextWithUsage("b".into(), usage(10, 20, 30, 40)),
        MockResponse::TextWithUsage("c".into(), usage(100, 200, 300, 400)),
    ]);

    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![],
        system_prompt: String::new(),
    };
    let mut config = make_config(provider);
    // Two follow-ups, so the loop takes three turns in one run.
    let pending = std::sync::Arc::new(std::sync::Mutex::new(vec![
        AgentMessage::Llm(Message::user("second")),
        AgentMessage::Llm(Message::user("third")),
    ]));
    let handout = pending.clone();
    config.get_follow_up_messages = Some(Box::new(move || {
        let mut q = handout.lock().unwrap();
        if q.is_empty() {
            vec![]
        } else {
            vec![q.remove(0)]
        }
    }));

    agent_loop(
        vec![AgentMessage::Llm(Message::user("first"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    let stats = agent_end_stats(&collect_events(rx));
    assert_eq!(stats.turns, 3);
    assert_eq!(stats.usage.input, 111);
    assert_eq!(stats.usage.output, 222);
    assert_eq!(stats.usage.cache_read, 333);
    assert_eq!(stats.usage.cache_write, 444);
}

/// A run that produced no LLM turn reports zeros rather than a bogus rate.
#[tokio::test]
async fn rollup_of_an_empty_run_is_zero_not_nan() {
    let stats = SessionStats::default();
    assert_eq!(stats.turns, 0);
    assert_eq!(stats.cache_hit_rate(), 0.0);
    assert!(stats.cache_hit_rate().is_finite());
}

/// The wire format is frozen and archived streams predate `stats`. Without
/// `#[serde(default)]` on the field and on every `SessionStats` field, replaying
/// yesterday's JSONL fails outright.
#[test]
fn archived_agent_end_without_stats_still_deserializes() {
    let legacy = r#"{"type":"agentEnd","messages":[]}"#;
    let event: AgentEvent = serde_json::from_str(legacy).expect("legacy agentEnd must load");
    match event {
        AgentEvent::AgentEnd { stats, .. } => assert_eq!(stats, SessionStats::default()),
        other => panic!("wrong variant: {other:?}"),
    }

    // ...and a partially-written rollup, which is what a future field addition
    // looks like to an older reader.
    let partial = r#"{"type":"agentEnd","messages":[],"stats":{"turns":3}}"#;
    let event: AgentEvent = serde_json::from_str(partial).expect("partial stats must load");
    match event {
        AgentEvent::AgentEnd { stats, .. } => {
            assert_eq!(stats.turns, 3);
            assert_eq!(stats.compactions, 0);
            assert_eq!(stats.cost_usd, None);
        }
        other => panic!("wrong variant: {other:?}"),
    }
}

/// `cost_usd` accrues whenever the model has a `cost`, zero rates included.
/// `None` means "cannot price this", never "free".
#[tokio::test]
async fn cost_accrues_when_rates_are_configured_and_stays_none_otherwise() {
    let responses = || {
        vec![
            MockResponse::TextWithUsage("a".into(), usage(1_000_000, 0, 0, 0)),
            MockResponse::TextWithUsage("b".into(), usage(0, 1_000_000, 0, 0)),
        ]
    };

    // Unpriced: no model_config at all.
    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(responses()));
    config.get_follow_up_messages = follow_up_once();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        agent_end_stats(&collect_events(rx)).cost_usd,
        None,
        "an unpriced model must report None, not Some(0.0)"
    );

    // Priced: $3/M in, $15/M out. One million of each => 3.0 + 15.0.
    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![],
        system_prompt: String::new(),
    };
    let mut priced = yoagent::provider::ModelConfig::anthropic("mock", "Mock");
    priced.cost = Some(yoagent::provider::CostConfig::new(3.0, 15.0));
    let mut config = make_config(MockProvider::new(responses()));
    config.model_config = Some(priced);
    config.get_follow_up_messages = follow_up_once();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let cost = agent_end_stats(&collect_events(rx))
        .cost_usd
        .expect("priced model must report a cost");
    assert!((cost - 18.0).abs() < 1e-9, "cost {cost} != 18.0");

    // Free: `Some` with zero rates is a known price of $0, not unknown.
    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![],
        system_prompt: String::new(),
    };
    let mut free = yoagent::provider::ModelConfig::mock();
    free.cost = Some(yoagent::provider::CostConfig::new(0.0, 0.0));
    let mut config = make_config(MockProvider::new(responses()));
    config.model_config = Some(free);
    config.get_follow_up_messages = follow_up_once();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        agent_end_stats(&collect_events(rx)).cost_usd,
        Some(0.0),
        "a free model must report Some(0.0), not None"
    );
}

/// Hand out exactly one follow-up, so the loop takes two turns.
fn follow_up_once() -> Option<Box<dyn Fn() -> Vec<AgentMessage> + Send + Sync>> {
    let pending = std::sync::Arc::new(std::sync::Mutex::new(vec![AgentMessage::Llm(
        Message::user("again"),
    )]));
    Some(Box::new(move || {
        let mut q = pending.lock().unwrap();
        if q.is_empty() {
            vec![]
        } else {
            vec![q.remove(0)]
        }
    }))
}

/// `total_tokens` is not summed: providers disagree on it (Anthropic never sets
/// it, Bedrock excludes cache), so a session-level sum would read as
/// authoritative while being 0 for every Anthropic run.
#[tokio::test]
async fn total_tokens_is_not_summed_into_the_rollup() {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![],
        system_prompt: String::new(),
    };
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &make_config(MockProvider::new(vec![MockResponse::TextWithUsage(
            "a".into(),
            usage(5, 6, 7, 8),
        )])),
        tx,
        CancellationToken::new(),
    )
    .await;

    let stats = agent_end_stats(&collect_events(rx));
    assert_eq!(stats.usage.input, 5);
    assert_eq!(
        stats.usage.total_tokens, 0,
        "total_tokens must stay 0; derive a total from the components"
    );
}

/// A strategy that never changes anything must not be counted. This is the
/// most likely implementation slip — counting *invocations* of `compact`
/// rather than *effective* compactions — and it would make the number useless
/// for anyone tuning a strategy.
#[tokio::test]
async fn a_no_op_compaction_is_not_counted() {
    struct NoOp;
    impl yoagent::context::CompactionStrategy for NoOp {
        fn compact(
            &self,
            messages: Vec<AgentMessage>,
            _config: &yoagent::context::ContextConfig,
        ) -> Vec<AgentMessage> {
            messages
        }
    }

    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(vec![
        MockResponse::TextWithUsage("a".into(), usage(10, 10, 0, 0)),
        MockResponse::TextWithUsage("b".into(), usage(10, 10, 0, 0)),
    ]));
    // A tiny budget guarantees `compact` is called on every turn.
    config.context_config = Some(yoagent::context::ContextConfig {
        max_context_tokens: 10,
        system_prompt_tokens: 0,
        ..Default::default()
    });
    config.compaction_strategy = Some(std::sync::Arc::new(NoOp));
    config.get_follow_up_messages = follow_up_once();

    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    assert_eq!(
        agent_end_stats(&collect_events(rx)).compactions,
        0,
        "compact() ran every turn but changed nothing — nothing to count"
    );
}

/// The `||` clause the counting comment exists for: a strategy that rewrites
/// content in place, leaving the message count identical. A length-only check
/// silently misses it.
#[tokio::test]
async fn an_in_place_rewrite_is_counted_despite_an_unchanged_message_count() {
    struct ShrinkInPlace;
    impl yoagent::context::CompactionStrategy for ShrinkInPlace {
        fn compact(
            &self,
            messages: Vec<AgentMessage>,
            _config: &yoagent::context::ContextConfig,
        ) -> Vec<AgentMessage> {
            let before = messages.len();
            let out: Vec<AgentMessage> = messages
                .into_iter()
                .map(|m| match m {
                    AgentMessage::Llm(Message::User { timestamp, .. }) => {
                        AgentMessage::Llm(Message::User {
                            content: vec![Content::Text { text: "x".into() }],
                            timestamp,
                        })
                    }
                    other => other,
                })
                .collect();
            assert_eq!(out.len(), before, "this strategy must not change length");
            out
        }
    }

    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(vec![MockResponse::TextWithUsage(
        "a".into(),
        usage(10, 10, 0, 0),
    )]));
    config.context_config = Some(yoagent::context::ContextConfig {
        max_context_tokens: 10,
        system_prompt_tokens: 0,
        ..Default::default()
    });
    config.compaction_strategy = Some(std::sync::Arc::new(ShrinkInPlace));

    agent_loop(
        vec![AgentMessage::Llm(Message::user(
            "a considerably longer opening message than the replacement",
        ))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    assert_eq!(
        agent_end_stats(&collect_events(rx)).compactions,
        1,
        "token total moved while the count did not — the || clause must catch it"
    );
}

// ---------------------------------------------------------------------------
// Truncation → retrieval (issue #125)
// ---------------------------------------------------------------------------

struct StashBigTool;

#[async_trait::async_trait]
impl AgentTool for StashBigTool {
    fn name(&self) -> &str {
        "big_output"
    }
    fn label(&self) -> &str {
        "Big"
    }
    fn description(&self) -> &str {
        "emits many lines"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult {
            content: vec![Content::Text {
                text: (0..500)
                    .map(|i| format!("line {i}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            }],
            details: serde_json::Value::Null,
        })
    }
}

async fn run_with_sink(sink: Option<yoagent::shared_state::SharedState>) -> Vec<AgentMessage> {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![Box::new(StashBigTool)],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "big_output".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("done".into()),
    ]));
    config.context_config = Some(yoagent::context::ContextConfig {
        tool_output_max_lines: 20,
        ..Default::default()
    });
    config.tool_output_sink = sink;

    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await
}

fn tool_result_text(messages: &[AgentMessage]) -> String {
    messages
        .iter()
        .find_map(|m| match m {
            AgentMessage::Llm(Message::ToolResult { content, .. }) => Some(
                content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .expect("a tool result must be in history")
}

/// Opt-in: with no sink the behaviour is exactly what it was before, and the
/// marker must not advertise a retrieval that does not exist.
#[tokio::test]
async fn without_a_sink_truncation_is_unchanged() {
    let text = tool_result_text(&run_with_sink(None).await);
    assert!(text.contains("lines truncated"), "still truncated");
    assert!(
        !text.contains("shared_state"),
        "no sink means the marker must not name one: {text}"
    );
}

/// The whole point: what head-tail truncation elided is retrievable.
#[tokio::test]
async fn a_truncated_output_is_stashed_and_the_marker_names_the_key() {
    let state = yoagent::shared_state::SharedState::new();
    let messages = run_with_sink(Some(state.clone())).await;
    let text = tool_result_text(&messages);

    assert!(
        text.contains("lines truncated"),
        "context is still truncated"
    );
    assert!(
        text.contains("shared_state get"),
        "marker must tell the model how to retrieve: {text}"
    );

    // The key in the marker must actually resolve, and to the *full* output.
    let keys = state.keys().await;
    assert_eq!(keys.len(), 1, "exactly one stash, got {keys:?}");
    assert!(
        text.contains(&keys[0]),
        "marker names {:?} but the store holds {keys:?}",
        text
    );
    let full = state.get(&keys[0]).await.expect("key must resolve");
    assert!(full.contains("line 250"), "the elided middle must be there");
    assert!(
        full.lines().count() >= 500,
        "the whole output, not the truncation"
    );
}

/// Small outputs are not stashed — nothing was lost, so there is nothing to
/// retrieve, and a key per tool call would fill the store with noise.
#[tokio::test]
async fn output_that_fits_is_not_stashed() {
    struct SmallTool;
    #[async_trait::async_trait]
    impl AgentTool for SmallTool {
        fn name(&self) -> &str {
            "small"
        }
        fn label(&self) -> &str {
            "Small"
        }
        fn description(&self) -> &str {
            "short"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _p: serde_json::Value,
            _c: ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                content: vec![Content::Text { text: "ok".into() }],
                details: serde_json::Value::Null,
            })
        }
    }

    let state = yoagent::shared_state::SharedState::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![Box::new(SmallTool)],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "small".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("done".into()),
    ]));
    config.context_config = Some(yoagent::context::ContextConfig {
        tool_output_max_lines: 20,
        ..Default::default()
    });
    config.tool_output_sink = Some(state.clone());

    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    assert!(
        state.keys().await.is_empty(),
        "nothing elided, nothing stashed"
    );
}

/// A sink that always fails, to exercise the `Err` arm — previously uncovered.
struct FailingBackend;

#[async_trait::async_trait]
impl yoagent::shared_state::SharedStateBackend for FailingBackend {
    async fn get(
        &self,
        _k: &str,
    ) -> Result<Option<String>, yoagent::shared_state::SharedStateError> {
        Ok(None)
    }
    async fn set(
        &self,
        _k: &str,
        _v: String,
    ) -> Result<(), yoagent::shared_state::SharedStateError> {
        Err(yoagent::shared_state::SharedStateError::Io(
            std::io::Error::other("disk on fire"),
        ))
    }
    async fn remove(&self, _k: &str) -> Result<bool, yoagent::shared_state::SharedStateError> {
        Ok(false)
    }
    async fn keys(&self) -> Result<Vec<String>, yoagent::shared_state::SharedStateError> {
        Ok(vec![])
    }
    async fn summary(&self) -> Result<String, yoagent::shared_state::SharedStateError> {
        Ok(String::new())
    }
}

/// When the stash fails, the marker must fall back to the plain form rather
/// than promising a retrieval that cannot happen.
#[tokio::test]
async fn a_failed_stash_leaves_an_unkeyed_marker() {
    let sink = yoagent::shared_state::SharedState::with_backend(FailingBackend);
    let text = tool_result_text(&run_with_sink(Some(sink)).await);

    assert!(text.contains("lines truncated"), "still truncated");
    assert!(
        !text.contains("shared_state get"),
        "a failed stash must not advertise retrieval: {text}"
    );
}

/// Parallel tool execution is the default, so one turn can produce several
/// truncated results. Each needs its own key, and each key must resolve.
#[tokio::test]
async fn parallel_truncated_results_each_get_a_resolvable_key() {
    let state = yoagent::shared_state::SharedState::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![Box::new(StashBigTool)],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(vec![
        MockResponse::ToolCalls(vec![
            MockToolCall {
                provider_metadata: None,
                name: "big_output".into(),
                arguments: serde_json::json!({}),
            },
            MockToolCall {
                provider_metadata: None,
                name: "big_output".into(),
                arguments: serde_json::json!({}),
            },
        ]),
        MockResponse::Text("done".into()),
    ]));
    config.context_config = Some(yoagent::context::ContextConfig {
        tool_output_max_lines: 20,
        ..Default::default()
    });
    config.tool_output_sink = Some(state.clone());

    let messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    // Both tool results carry a marker, and every key named resolves.
    let named: Vec<String> = messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Llm(Message::ToolResult { content, .. }) => {
                content.iter().find_map(|c| match c {
                    Content::Text { text } => text
                        .split_once("shared_state get \"")
                        .and_then(|(_, rest)| rest.split_once('"').map(|(k, _)| k.to_string())),
                    _ => None,
                })
            }
            _ => None,
        })
        .collect();

    assert_eq!(
        named.len(),
        2,
        "both results must name a key, got {named:?}"
    );
    for key in &named {
        assert!(
            state.get(key).await.is_some(),
            "key {key} named in a marker must resolve"
        );
    }
}

/// The advertised public entry point. It does two things — registers the tool
/// and wires the sink — and neither half was covered: the other tests set
/// `config.tool_output_sink` directly, bypassing it entirely.
#[tokio::test]
async fn agent_with_shared_state_registers_the_tool_and_wires_the_sink() {
    use yoagent::provider::ModelConfig;

    let state = yoagent::shared_state::SharedState::new();
    let mut agent = Agent::from_provider(
        MockProvider::new(vec![
            MockResponse::ToolCalls(vec![MockToolCall {
                provider_metadata: None,
                name: "big_output".into(),
                arguments: serde_json::json!({}),
            }]),
            MockResponse::Text("done".into()),
        ]),
        ModelConfig::mock(),
    )
    .with_tools(vec![Box::new(StashBigTool)])
    .with_shared_state(state.clone())
    .with_context_config(yoagent::context::ContextConfig {
        tool_output_max_lines: 20,
        ..Default::default()
    });

    let mut rx = agent.prompt("go").await;
    while rx.recv().await.is_some() {}
    agent.finish().await;

    // Half one: the sink is wired, so the output was stashed.
    let keys = state.keys().await;
    assert_eq!(
        keys.len(),
        1,
        "with_shared_state must wire the sink, got {keys:?}"
    );

    // Half two: the tool is registered, so the model can act on the marker.
    let text = agent
        .messages()
        .iter()
        .find_map(|m| match m {
            AgentMessage::Llm(Message::ToolResult { content, .. }) => {
                content.iter().find_map(|c| match c {
                    Content::Text { text } => Some(text.clone()),
                    _ => None,
                })
            }
            _ => None,
        })
        .expect("a tool result");
    assert!(
        text.contains(&keys[0]),
        "the marker must name the stashed key: {text}"
    );
}

/// Calling it twice must not register two tools — providers reject duplicate
/// tool names with a 400, which would brick the agent at the first request.
#[tokio::test]
async fn with_shared_state_is_idempotent() {
    use yoagent::provider::ModelConfig;

    let state = yoagent::shared_state::SharedState::new();
    let mut agent = Agent::from_provider(MockProvider::text("hi"), ModelConfig::mock())
        .with_shared_state(state.clone())
        .with_shared_state(state);

    let mut rx = agent.prompt("go").await;
    while rx.recv().await.is_some() {}
    agent.finish().await;
    // The run completes; a duplicate tool name would have been a build-time
    // duplicate in the tool list handed to the provider.
    assert!(!agent.messages().is_empty());
}

// ---------------------------------------------------------------------------
// Loop detection (issue #126)
// ---------------------------------------------------------------------------

fn loop_events(events: &[AgentEvent]) -> Vec<(String, usize, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::LoopDetected {
                tool_name,
                repetitions,
                aborted,
                ..
            } => Some((tool_name.clone(), *repetitions, *aborted)),
            _ => None,
        })
        .collect()
}

fn repeat_call(n: usize, args: serde_json::Value) -> Vec<MockResponse> {
    (0..n)
        .map(|_| {
            MockResponse::ToolCalls(vec![MockToolCall {
                provider_metadata: None,
                name: "silent_tool".into(),
                arguments: args.clone(),
            }])
        })
        .collect()
}

/// Like [`run_with_limits`] but also returns the final transcript.
///
/// The events alone were what every loop-detection test asserted on, and that
/// is exactly how a transcript-corrupting bug shipped: the nudge was injected
/// between an assistant's `tool_use` blocks and their `tool_result`s, a shape
/// every provider rejects, while the event stream looked perfect.
async fn run_with_limits_msgs(
    responses: Vec<MockResponse>,
    limits: yoagent::context::ExecutionLimits,
) -> (Vec<AgentEvent>, Vec<AgentMessage>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![Box::new(SilentTool)],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(responses));
    config.execution_limits = Some(limits);
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    (collect_events(rx), context.messages)
}

/// Every `tool_use` an assistant emits must be answered by `tool_result`s
/// before any other message intervenes.
///
/// `src/context.rs` calls an unanswered call "an orphan every provider
/// rejects", and `llm_compaction.rs` has a dedicated test for it on the
/// compaction path. This is the same invariant on the loop path.
fn assert_tool_calls_are_answered(messages: &[AgentMessage], context: &str) {
    let mut pending: Vec<String> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        let AgentMessage::Llm(msg) = m else { continue };
        match msg {
            Message::Assistant { content, .. } => {
                assert!(
                    pending.is_empty(),
                    "{context}: assistant at [{i}] while {pending:?} are still unanswered"
                );
                pending = content
                    .iter()
                    .filter_map(|c| match c {
                        Content::ToolCall { id, .. } => Some(id.clone()),
                        _ => None,
                    })
                    .collect();
            }
            Message::ToolResult { tool_call_id, .. } => {
                let at = pending.iter().position(|p| p == tool_call_id);
                assert!(
                    at.is_some(),
                    "{context}: tool_result at [{i}] for {tool_call_id:?} answers no open call"
                );
                pending.remove(at.unwrap());
            }
            Message::User { .. } => {
                assert!(
                    pending.is_empty(),
                    "{context}: a user message at [{i}] lands between an assistant's tool_use \
                     and its tool_result — {pending:?} still unanswered. Every provider rejects \
                     this: Anthropic wants tool_result blocks first in the next message, OpenAI \
                     wants tool messages for each tool_call_id"
                );
            }
        }
    }
    assert!(
        pending.is_empty(),
        "{context}: run ended with {pending:?} unanswered — the agent is unusable for any \
         later prompt, because the orphan stays in its history"
    );
}

async fn run_with_limits(
    responses: Vec<MockResponse>,
    limits: yoagent::context::ExecutionLimits,
) -> Vec<AgentEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![Box::new(SilentTool)],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(responses));
    config.execution_limits = Some(limits);
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    collect_events(rx)
}

/// The steer nudge must not orphan the tool calls it interrupts.
///
/// Regression: the nudge was pushed into the transcript the moment the verdict
/// came back, which is *before* the tools run. The next provider request then
/// carried `assistant(tool_use) -> user(text) -> user(tool_result)` and 400'd,
/// with an error naming tool_result blocks rather than loop detection.
#[tokio::test]
async fn a_steer_nudge_does_not_orphan_the_tool_calls_it_interrupts() {
    let (_events, messages) = run_with_limits_msgs(
        repeat_call(6, serde_json::json!({"q": "same"})),
        yoagent::context::ExecutionLimits::default()
            .with_max_consecutive_identical_tool_calls(Some(3)),
    )
    .await;
    assert_tool_calls_are_answered(&messages, "steer");
}

/// An abort must answer the outstanding calls before it stops.
///
/// Worse than a failed turn: `Agent::prompt` keeps these messages, so an
/// orphaned `tool_use` poisons the agent and *every later* prompt fails too.
#[tokio::test]
async fn an_abort_answers_its_outstanding_tool_calls_before_stopping() {
    let (events, messages) = run_with_limits_msgs(
        repeat_call(12, serde_json::json!({"q": "same"})),
        yoagent::context::ExecutionLimits::default()
            .with_max_consecutive_identical_tool_calls(Some(3)),
    )
    .await;
    assert!(
        loop_events(&events).iter().any(|(_, _, a)| *a),
        "this fixture must reach an abort or the test proves nothing"
    );
    assert_tool_calls_are_answered(&messages, "abort");
}

/// An abort stops the run. Halting *is* the feature — the other limits all
/// fire eventually, but only after burning the whole budget.
#[tokio::test]
async fn an_abort_actually_halts_the_run() {
    let (events, _messages) = run_with_limits_msgs(
        repeat_call(40, serde_json::json!({"q": "same"})),
        yoagent::context::ExecutionLimits::default()
            .with_max_consecutive_identical_tool_calls(Some(3)),
    )
    .await;
    let turns = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::TurnStart))
        .count();
    assert!(
        turns < 40,
        "the run consumed all 40 turns despite aborting — it did not stop, got {turns}"
    );
}

/// Loop detection is on by default. Nothing else pins the shipped default, so
/// flipping it to `None` disabled the whole feature with a green suite.
#[test]
fn loop_detection_is_enabled_by_default() {
    assert_eq!(
        yoagent::context::ExecutionLimits::default().max_consecutive_identical_tool_calls,
        Some(3),
        "loop detection must ship on; a change here turns it off for everyone who \
         never sets the field"
    );
}

/// The messages the model reads must not carry accidental whitespace.
///
/// Regression: the literals were wrapped across source lines without `\`
/// continuations, baking ~40 spaces mid-sentence into the model's context.
/// `rustfmt` does not touch literal contents and clippy has no lint for it.
#[tokio::test]
async fn loop_detection_messages_are_clean_prose() {
    let (_events, messages) = run_with_limits_msgs(
        repeat_call(12, serde_json::json!({"q": "same"})),
        yoagent::context::ExecutionLimits::default()
            .with_max_consecutive_identical_tool_calls(Some(3)),
    )
    .await;
    let injected: Vec<String> = messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Llm(Message::User { content, .. }) => {
                content.iter().find_map(|c| match c {
                    Content::Text { text } if text.starts_with('[') => Some(text.clone()),
                    _ => None,
                })
            }
            _ => None,
        })
        .collect();
    assert!(
        !injected.is_empty(),
        "expected loop-detection messages in the transcript"
    );
    for text in &injected {
        assert!(
            !text.contains("  "),
            "loop-detection text reaches the model with a run of spaces: {text:?}"
        );
    }
}

/// The threshold is exact: `Some(n)` trips on the nth consecutive call, not
/// the (n+1)th.
///
/// The existing tests feed 12 repeats and assert only that *some* steer
/// occurred, so `>=` could become `>` unnoticed and every user would get one
/// extra wasted call before intervention.
#[test]
fn the_threshold_trips_on_the_nth_consecutive_call() {
    use yoagent::context::{ExecutionLimits, ExecutionTracker, LoopVerdict};
    let mut tracker = ExecutionTracker::new(
        ExecutionLimits::default().with_max_consecutive_identical_tool_calls(Some(3)),
    );
    let call = |n: &str| vec![(n.to_string(), serde_json::json!({"q": 1}))];

    assert_eq!(tracker.record_tool_calls(&call("a")), LoopVerdict::Continue);
    assert_eq!(tracker.record_tool_calls(&call("a")), LoopVerdict::Continue);
    assert!(
        matches!(
            tracker.record_tool_calls(&call("a")),
            LoopVerdict::Steer { repetitions: 3, .. }
        ),
        "the 3rd consecutive call must steer, and report 3 repetitions"
    );
}

/// Duplicates inside a single batch count.
///
/// This is the motivating case in `record_tool_calls`'s own doc — with
/// `Parallel` execution a model can emit the same call three times in one
/// message and never take a second turn — but every fixture emitted one call
/// per response, so only the across-turns path was ever walked.
#[test]
fn identical_calls_within_one_batch_trip_the_detector() {
    use yoagent::context::{ExecutionLimits, ExecutionTracker, LoopVerdict};
    let mut tracker = ExecutionTracker::new(
        ExecutionLimits::default().with_max_consecutive_identical_tool_calls(Some(3)),
    );
    let batch = vec![
        ("bash".to_string(), serde_json::json!({"cmd": "ls"})),
        ("bash".to_string(), serde_json::json!({"cmd": "ls"})),
        ("bash".to_string(), serde_json::json!({"cmd": "ls"})),
    ];
    assert!(
        matches!(
            tracker.record_tool_calls(&batch),
            LoopVerdict::Steer { repetitions: 3, .. }
        ),
        "three identical calls in one message must trip without a second turn"
    );
}

/// The worst verdict in a batch wins.
///
/// Regression: the loop stopped at the first escalation, so an `Abort` later in
/// the batch was downgraded to an earlier `Steer` — and that later signature
/// never reached `steered`, giving it a free pass on the next turn too.
#[test]
fn a_batch_reports_its_most_severe_verdict() {
    use yoagent::context::{ExecutionLimits, ExecutionTracker, LoopVerdict};
    let mut tracker = ExecutionTracker::new(
        ExecutionLimits::default().with_max_consecutive_identical_tool_calls(Some(3)),
    );
    let b = |n: &str| (n.to_string(), serde_json::json!({"q": 1}));

    // Get "b" steered first, so a later trip on it is an abort.
    assert!(matches!(
        tracker.record_tool_calls(&[b("b"), b("b"), b("b")]),
        LoopVerdict::Steer { .. }
    ));

    // "a" trips for the first time (steer) and "b" trips again (abort) in one
    // batch. Abort must win regardless of order.
    let verdict = tracker.record_tool_calls(&[b("a"), b("a"), b("a"), b("b"), b("b"), b("b")]);
    assert!(
        matches!(&verdict, LoopVerdict::Abort { tool_name, .. } if tool_name == "b"),
        "an abort later in the batch must not be downgraded to the earlier steer, got {verdict:?}"
    );
}

/// Signature comparison is structural, not textual: two calls differing only
/// in key order are the same call.
#[test]
fn key_order_does_not_disguise_a_repeat() {
    use yoagent::context::{ExecutionLimits, ExecutionTracker, LoopVerdict};
    let mut tracker = ExecutionTracker::new(
        ExecutionLimits::default().with_max_consecutive_identical_tool_calls(Some(2)),
    );
    let a = vec![("t".to_string(), serde_json::json!({"x": 1, "y": 2}))];
    let b = vec![("t".to_string(), serde_json::json!({"y": 2, "x": 1}))];
    assert_eq!(tracker.record_tool_calls(&a), LoopVerdict::Continue);
    assert!(
        matches!(tracker.record_tool_calls(&b), LoopVerdict::Steer { .. }),
        "reordered keys are the same call — string comparison would miss the loop"
    );
}

/// A second signature that is steered must not make the first signature look
/// already steered (or vice versa).
#[test]
fn steered_signatures_are_tracked_independently() {
    use yoagent::context::{ExecutionLimits, ExecutionTracker, LoopVerdict};
    let mut tracker = ExecutionTracker::new(
        ExecutionLimits::default().with_max_consecutive_identical_tool_calls(Some(2)),
    );
    let call = |name: &str| vec![(name.to_string(), serde_json::json!({"q": 1}))];

    assert_eq!(tracker.record_tool_calls(&call("a")), LoopVerdict::Continue);
    assert!(matches!(
        tracker.record_tool_calls(&call("a")),
        LoopVerdict::Steer { tool_name, .. } if tool_name == "a"
    ));
    assert_eq!(tracker.record_tool_calls(&call("b")), LoopVerdict::Continue);
    assert!(matches!(
        tracker.record_tool_calls(&call("b")),
        LoopVerdict::Steer { tool_name, .. } if tool_name == "b"
    ));
    assert_eq!(tracker.record_tool_calls(&call("a")), LoopVerdict::Continue);
    assert!(matches!(
        tracker.record_tool_calls(&call("a")),
        LoopVerdict::Abort { tool_name, .. } if tool_name == "a"
    ));
}

/// `Some(0)` disables the check rather than tripping on every call.
#[test]
fn a_zero_threshold_disables_the_check() {
    use yoagent::context::{ExecutionLimits, ExecutionTracker, LoopVerdict};
    let mut tracker = ExecutionTracker::new(
        ExecutionLimits::default().with_max_consecutive_identical_tool_calls(Some(0)),
    );
    let call = vec![("t".to_string(), serde_json::json!({}))];
    for _ in 0..10 {
        assert_eq!(tracker.record_tool_calls(&call), LoopVerdict::Continue);
    }
}

/// Alternating calls are deliberately *not* detected, and this pins that so the
/// trade-off is a decision rather than a surprise.
///
/// Widening to a windowed count would regress
/// `an_interleaved_different_call_resets_the_counter` — an agent working
/// through a list calls one tool repeatedly and legitimately.
#[test]
fn alternating_calls_are_not_detected_by_design() {
    use yoagent::context::{ExecutionLimits, ExecutionTracker, LoopVerdict};
    let mut tracker = ExecutionTracker::new(
        ExecutionLimits::default().with_max_consecutive_identical_tool_calls(Some(3)),
    );
    for i in 0..50 {
        let name = if i % 2 == 0 { "a" } else { "b" };
        assert_eq!(
            tracker.record_tool_calls(&[(name.to_string(), serde_json::json!({}))]),
            LoopVerdict::Continue,
            "the consecutive detector must not fire on alternating calls"
        );
    }
}

/// Three identical calls steer; continued repetition aborts. The steer comes
/// first on purpose — a model repeating a call is often retrying something
/// transient, and aborting immediately would regress that.
#[tokio::test]
async fn repeated_identical_calls_steer_then_abort() {
    let events = run_with_limits(
        repeat_call(12, serde_json::json!({"q": "same"})),
        yoagent::context::ExecutionLimits::default()
            .with_max_consecutive_identical_tool_calls(Some(3)),
    )
    .await;

    let detected = loop_events(&events);
    assert!(
        detected.iter().any(|(_, _, aborted)| !aborted),
        "the first trip must steer, got {detected:?}"
    );
    assert!(
        detected.iter().any(|(_, _, aborted)| *aborted),
        "continued repetition must abort, got {detected:?}"
    );

    // Steer strictly precedes abort.
    let first_abort = detected.iter().position(|(_, _, a)| *a).unwrap();
    let first_steer = detected.iter().position(|(_, _, a)| !*a).unwrap();
    assert!(
        first_steer < first_abort,
        "steer must come first: {detected:?}"
    );
}

/// Distinct arguments are not a loop. This is the false positive that would
/// make the feature worse than useless — an agent working through a list of
/// files calls one tool repeatedly and legitimately.
#[tokio::test]
async fn distinct_arguments_never_trip() {
    let responses: Vec<MockResponse> = (0..12)
        .map(|i| {
            MockResponse::ToolCalls(vec![MockToolCall {
                provider_metadata: None,
                name: "silent_tool".into(),
                arguments: serde_json::json!({ "file": format!("f{i}.rs") }),
            }])
        })
        .collect();

    let events = run_with_limits(
        responses,
        yoagent::context::ExecutionLimits::default()
            .with_max_consecutive_identical_tool_calls(Some(3)),
    )
    .await;
    assert!(
        loop_events(&events).is_empty(),
        "distinct arguments are progress, not repetition"
    );
}

/// A different call between repeats breaks the streak.
#[tokio::test]
async fn an_interleaved_different_call_resets_the_counter() {
    let mut responses = Vec::new();
    for i in 0..12 {
        responses.push(MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "silent_tool".into(),
            // same, same, different, repeating — never 3 in a row
            arguments: if i % 3 == 2 {
                serde_json::json!({"q": "other"})
            } else {
                serde_json::json!({"q": "same"})
            },
        }]));
    }

    let events = run_with_limits(
        responses,
        yoagent::context::ExecutionLimits::default()
            .with_max_consecutive_identical_tool_calls(Some(3)),
    )
    .await;
    assert!(
        loop_events(&events).is_empty(),
        "a streak broken before the threshold is not a loop"
    );
}

/// `None` disables the check entirely.
#[tokio::test]
async fn detection_can_be_switched_off() {
    let events = run_with_limits(
        repeat_call(12, serde_json::json!({"q": "same"})),
        yoagent::context::ExecutionLimits::default()
            .with_max_consecutive_identical_tool_calls(None),
    )
    .await;
    assert!(
        loop_events(&events).is_empty(),
        "None must disable detection"
    );
}

// ---------------------------------------------------------------------------
// Multimodal + scoped stash (issue #134)
// ---------------------------------------------------------------------------

/// A tool result carrying text, an image, and more text.
struct MultimodalTool;

#[async_trait::async_trait]
impl AgentTool for MultimodalTool {
    fn name(&self) -> &str {
        "multimodal"
    }
    fn label(&self) -> &str {
        "Multimodal"
    }
    fn description(&self) -> &str {
        "emits text, an image, and more text"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _p: serde_json::Value,
        _c: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let long = |tag: &str| {
            (0..300)
                .map(|i| format!("{tag} {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        Ok(ToolResult {
            content: vec![
                Content::Text {
                    text: long("alpha"),
                },
                Content::Image {
                    data: "AAAA".into(),
                    mime_type: "image/png".into(),
                },
                Content::Text {
                    text: long("omega"),
                },
            ],
            details: serde_json::Value::Null,
        })
    }
}

fn markers_in(messages: &[AgentMessage]) -> Vec<String> {
    messages
        .iter()
        .flat_map(|m| match m {
            AgentMessage::Llm(Message::ToolResult { content, .. }) => content
                .iter()
                .filter_map(|c| match c {
                    Content::Text { text } => text
                        .split_once("shared_state get \"")
                        .and_then(|(_, r)| r.split_once('"').map(|(k, _)| k.to_string())),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => vec![],
        })
        .collect()
}

/// Each marker must resolve to *its own* block. Sharing one key across blocks
/// made every fetch return all blocks concatenated, with the image between
/// them silently dropped — so what the model got back was never the block whose
/// marker it followed.
#[tokio::test]
async fn each_text_block_gets_its_own_key_and_resolves_to_itself() {
    let state = yoagent::shared_state::SharedState::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![Box::new(MultimodalTool)],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "multimodal".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("done".into()),
    ]));
    config.context_config = Some(yoagent::context::ContextConfig {
        tool_output_max_lines: 20,
        ..Default::default()
    });
    config.tool_output_sink = Some(state.clone());

    let messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    let keys = markers_in(&messages);
    assert_eq!(
        keys.len(),
        2,
        "one marker per truncated text block: {keys:?}"
    );
    assert_ne!(keys[0], keys[1], "blocks must not share a key: {keys:?}");

    // Each key resolves to exactly the block whose marker named it.
    let first = state.get(&keys[0]).await.expect("first key resolves");
    let second = state.get(&keys[1]).await.expect("second key resolves");
    assert!(
        first.contains("alpha 150") && !first.contains("omega"),
        "the first marker's key must return only the first block"
    );
    assert!(
        second.contains("omega 150") && !second.contains("alpha"),
        "the second marker's key must return only the second block"
    );

    // The image survives in the transcript untouched — truncation never
    // rewrote it, and the stash never claimed to hold it.
    let has_image = messages.iter().any(|m| match m {
        AgentMessage::Llm(Message::ToolResult { content, .. }) => {
            content.iter().any(|c| matches!(c, Content::Image { .. }))
        }
        _ => false,
    });
    assert!(has_image, "non-text content must pass through untouched");

    // The two blocks share the result's 20 lines, rather than taking 20 each.
    let lines: Vec<usize> = messages
        .iter()
        .find_map(|m| match m {
            AgentMessage::Llm(Message::ToolResult { content, .. }) => Some(
                content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(text.lines().count()),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        })
        .expect("a tool result");
    assert_eq!(lines, [10, 10]);
}

/// Only the second text block is long enough to truncate, so `marked` is
/// `[2]` while `blocks` holds entries at 0 and 2. Every other multi-block test
/// truncates *all* blocks, which makes `marked`'s values and `blocks`'
/// positions coincide — hiding the natural refactor
/// (`marked.iter().enumerate()` indexing `blocks[n]`) that would store one
/// block's text under another block's key.
#[tokio::test]
async fn a_partially_truncated_result_keys_the_right_block() {
    struct ShortThenLong;
    #[async_trait::async_trait]
    impl AgentTool for ShortThenLong {
        fn name(&self) -> &str {
            "short_then_long"
        }
        fn label(&self) -> &str {
            "Mixed"
        }
        fn description(&self) -> &str {
            "a short block, an image, then a long one"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _p: serde_json::Value,
            _c: ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                content: vec![
                    Content::Text {
                        text: "short and safe".into(),
                    },
                    Content::Image {
                        data: "AAAA".into(),
                        mime_type: "image/png".into(),
                    },
                    Content::Text {
                        text: (0..300)
                            .map(|i| format!("omega {i}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    },
                ],
                details: serde_json::Value::Null,
            })
        }
    }

    let state = yoagent::shared_state::SharedState::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![Box::new(ShortThenLong)],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "short_then_long".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("done".into()),
    ]));
    config.context_config = Some(yoagent::context::ContextConfig {
        tool_output_max_lines: 20,
        ..Default::default()
    });
    config.tool_output_sink = Some(state.clone());

    let messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    let keys = markers_in(&messages);
    assert_eq!(keys.len(), 1, "only the long block truncates: {keys:?}");
    assert!(
        keys[0].ends_with("-b2"),
        "the key must name the long block's own position (2), not its ordinal \
         among text blocks (1): {}",
        keys[0]
    );
    let full = state.get(&keys[0]).await.expect("the key resolves");
    assert!(
        full.contains("omega 150") && !full.contains("short and safe"),
        "the key must return the block whose marker named it"
    );
}

/// Image-only results are correctly benign: nothing truncates, so nothing is
/// stashed and no marker appears. Pinned so a future change to the stash gate
/// cannot regress it into storing an empty string under a live key.
#[tokio::test]
async fn an_image_only_result_stashes_nothing() {
    struct ImageOnly;
    #[async_trait::async_trait]
    impl AgentTool for ImageOnly {
        fn name(&self) -> &str {
            "image_only"
        }
        fn label(&self) -> &str {
            "Image"
        }
        fn description(&self) -> &str {
            "an image and nothing else"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _p: serde_json::Value,
            _c: ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                content: vec![Content::Image {
                    data: "AAAA".into(),
                    mime_type: "image/png".into(),
                }],
                details: serde_json::Value::Null,
            })
        }
    }

    let state = yoagent::shared_state::SharedState::new();
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut context = AgentContext {
        messages: vec![],
        tools: vec![Box::new(ImageOnly)],
        system_prompt: String::new(),
    };
    let mut config = make_config(MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: "image_only".into(),
            arguments: serde_json::json!({}),
        }]),
        MockResponse::Text("done".into()),
    ]));
    config.context_config = Some(yoagent::context::ContextConfig {
        tool_output_max_lines: 20,
        ..Default::default()
    });
    config.tool_output_sink = Some(state.clone());

    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    assert!(
        state.keys().await.is_empty(),
        "nothing was elided, so nothing may be stored"
    );
}

// ---------------------------------------------------------------------------
// Unparsed (truncated) tool arguments — #167
// ---------------------------------------------------------------------------

/// Records the transcript each turn is sent, then delegates to a MockProvider.
/// With `tool_turn_stop` set, a turn carrying tool calls reports that stop
/// reason instead of the mock's `ToolUse` — how a real provider reports a
/// call cut off at the output token limit.
struct RecordingProvider {
    inner: MockProvider,
    seen: std::sync::Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
    tool_turn_stop: Option<StopReason>,
}

#[async_trait::async_trait]
impl StreamProvider for RecordingProvider {
    async fn stream(
        &self,
        config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<yoagent::Message, ProviderError> {
        self.seen.lock().unwrap().push(config.messages.clone());
        let mut message = self.inner.stream(config, tx, cancel).await?;
        if let (
            Some(forced),
            Message::Assistant {
                content,
                stop_reason,
                ..
            },
        ) = (&self.tool_turn_stop, &mut message)
        {
            if content
                .iter()
                .any(|c| matches!(c, Content::ToolCall { .. }))
            {
                *stop_reason = forced.clone();
            }
        }
        Ok(message)
    }
}

/// Counts its executions; the name is set per instance.
struct CountingTool {
    name: &'static str,
    runs: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl AgentTool for CountingTool {
    fn name(&self) -> &str {
        self.name
    }
    fn label(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "counts runs"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ToolResult {
            content: vec![Content::Text { text: "ran".into() }],
            details: serde_json::Value::Null,
        })
    }
}

/// A tool call whose streamed arguments were cut off mid-JSON must not run
/// on `{}` defaults: the loop answers it with an error tool result the model
/// sees next turn, and keeps going. A zero-argument sibling call (empty
/// argument stream) in the same turn still runs normally — the empty vs
/// malformed distinction is the load-bearing one.
#[tokio::test]
async fn unparsed_tool_arguments_are_not_executed() {
    use yoagent::provider::parse_tool_arguments;

    let truncated = parse_tool_arguments(r#"{"paths":"#);
    let empty = parse_tool_arguments("");
    assert_eq!(empty, serde_json::json!({}));

    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = RecordingProvider {
        inner: MockProvider::new(vec![
            MockResponse::ToolCalls(vec![
                MockToolCall {
                    provider_metadata: None,
                    name: "delete_files".into(),
                    arguments: truncated,
                },
                MockToolCall {
                    provider_metadata: None,
                    name: "list_files".into(),
                    arguments: empty,
                },
            ]),
            MockResponse::Text("retrying".into()),
        ]),
        seen: seen.clone(),
        tool_turn_stop: None,
    };
    let mut config = make_config(MockProvider::text("unused"));
    config.provider = std::sync::Arc::new(provider);

    let delete_runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let list_runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![
            Box::new(CountingTool {
                name: "delete_files",
                runs: delete_runs.clone(),
            }),
            Box::new(CountingTool {
                name: "list_files",
                runs: list_runs.clone(),
            }),
        ],
    };

    let (tx, rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("clean up"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    assert_eq!(
        delete_runs.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a call with truncated arguments must not run on its defaults"
    );
    assert_eq!(
        list_runs.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a zero-argument call streamed as \"\" must still run"
    );

    // The loop continued: the second turn was requested, carrying the error.
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "the loop must continue to a second turn");
    let results: Vec<(&str, bool, String)> = seen[1]
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult {
                tool_name,
                is_error,
                content,
                ..
            } => Some((
                tool_name.as_str(),
                *is_error,
                content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            )),
            _ => None,
        })
        .collect();
    let (_, is_error, text) = results
        .iter()
        .find(|(n, ..)| *n == "delete_files")
        .expect("the truncated call must be answered with a tool result");
    assert!(*is_error, "the answer must be an error result");
    assert!(
        text.contains("cut off") && text.contains("The tool was not run"),
        "the model must be told why, got: {text}"
    );
    assert!(
        text.contains("Do not resend the same call unchanged"),
        "the model must not be told to retry verbatim — the same call would be cut \
         off again, got: {text}"
    );
    let (_, list_error, _) = results
        .iter()
        .find(|(n, ..)| *n == "list_files")
        .expect("the zero-argument call's result must be present");
    assert!(!*list_error);

    // UI pairing: the unexecuted call still gets Start and End events.
    let events = collect_events(rx);
    let ended_as_error = events.iter().any(|e| {
        matches!(e, AgentEvent::ToolExecutionEnd { tool_name, is_error: true, .. }
            if tool_name == "delete_files")
    });
    assert!(ended_as_error);
}

/// Runs one tool-call turn through the loop with a single `write_file` call
/// carrying `arguments`, and returns (tool runs, provider requests, the
/// call's error-result text if it was answered as an error).
async fn run_single_marked_call(
    arguments: serde_json::Value,
    tool_turn_stop: Option<StopReason>,
) -> (usize, usize, Option<String>) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = RecordingProvider {
        inner: MockProvider::new(vec![
            MockResponse::ToolCalls(vec![MockToolCall {
                provider_metadata: None,
                name: "write_file".into(),
                arguments,
            }]),
            MockResponse::Text("ok".into()),
        ]),
        seen: seen.clone(),
        tool_turn_stop,
    };
    let mut config = make_config(MockProvider::text("unused"));
    config.provider = std::sync::Arc::new(provider);

    let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(CountingTool {
            name: "write_file",
            runs: runs.clone(),
        })],
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("write it"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;

    let seen = seen.lock().unwrap();
    let error_text = seen.get(1).and_then(|msgs| {
        msgs.iter().find_map(|m| match m {
            Message::ToolResult {
                is_error: true,
                content,
                ..
            } => Some(
                content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
    });
    (
        runs.load(std::sync::atomic::Ordering::SeqCst),
        seen.len(),
        error_text,
    )
}

/// The realistic shape of #167: the provider reports `StopReason::Length`
/// (max_tokens hit mid-arguments), not `ToolUse`. The loop must still
/// extract the call, answer it with the error result — not run it — and
/// continue to the next turn. Only Error/Aborted end the run early.
#[tokio::test]
async fn a_length_turn_with_a_truncated_call_is_answered_and_the_loop_continues() {
    let truncated = yoagent::provider::parse_tool_arguments(r#"{"path":"a.txt","content":"lo"#);
    let (runs, requests, error_text) =
        run_single_marked_call(truncated, Some(StopReason::Length)).await;
    assert_eq!(runs, 0, "a truncated call must not run");
    assert_eq!(
        requests, 2,
        "a Length turn with a tool call must continue to the next turn"
    );
    let text = error_text.expect("the truncated call must be answered with an error result");
    assert!(
        text.contains("cut off") && text.contains("output token limit"),
        "got: {text}"
    );
}

/// Double-encoded arguments (a JSON string holding the object) are valid
/// JSON but not an object; they are answered with an error naming that,
/// never run with every field read as missing.
#[tokio::test]
async fn double_encoded_arguments_are_answered_not_run() {
    let raw = r#""{\"path\":\"src\"}""#;
    let args = yoagent::provider::parse_tool_arguments(raw);
    let (runs, requests, error_text) = run_single_marked_call(args, None).await;
    assert_eq!(
        runs, 0,
        "a call whose arguments are a JSON string must not run"
    );
    assert_eq!(requests, 2, "the loop continues");
    let text = error_text.expect("answered with an error result");
    assert!(
        text.contains("not a JSON object") && text.contains("a string"),
        "the error must say what was wrong, not claim truncation; got: {text}"
    );
    assert!(!text.contains("cut off"), "got: {text}");
}

/// Complete but malformed JSON is a syntax error, not a truncation: telling
/// the model to "make the arguments smaller" would have it resend the same
/// mistake in pieces.
#[tokio::test]
async fn malformed_but_complete_arguments_are_not_called_cut_off() {
    for raw in [r#"{"a":1,}"#, r#"{"a":1}{"b":2}"#] {
        let args = yoagent::provider::parse_tool_arguments(raw);
        let (runs, requests, error_text) = run_single_marked_call(args, None).await;
        assert_eq!(runs, 0, "{raw}: malformed arguments must not run");
        assert_eq!(requests, 2, "{raw}: the loop continues");
        let text = error_text.expect("answered with an error result");
        assert!(text.contains("not valid JSON"), "{raw}: got: {text}");
        assert!(!text.contains("cut off"), "{raw}: got: {text}");
    }
}

// ---------------------------------------------------------------------------
// Failed attempts are drained and closed, not raced
// ---------------------------------------------------------------------------

/// How a failing attempt of [`FailingProvider`] behaves before it returns
/// its retryable error.
#[derive(Clone, Copy)]
enum Failure {
    /// `Start`, a text delta, then the error: the loop must close the message.
    Partial,
    /// The error with no events at all: there is no message to close.
    BeforeStart,
    /// `Start`, a delta, and the provider's own `StreamEvent::Error`, then the
    /// error: the provider closed the message, so the loop must not again.
    ClosedByProvider,
}

/// Fails its first `failures` attempts as `mode` says; afterwards answers
/// with `inner`.
struct FailingProvider {
    attempts: std::sync::atomic::AtomicUsize,
    failures: usize,
    mode: Failure,
    inner: MockProvider,
}

#[async_trait::async_trait]
impl StreamProvider for FailingProvider {
    async fn stream(
        &self,
        config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<yoagent::Message, ProviderError> {
        let attempt = self
            .attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if attempt >= self.failures {
            return self.inner.stream(config, tx, cancel).await;
        }
        if !matches!(self.mode, Failure::BeforeStart) {
            let _ = tx.send(StreamEvent::Start);
            let _ = tx.send(StreamEvent::TextDelta {
                content_index: 0,
                delta: format!("partial-{attempt}"),
            });
        }
        if matches!(self.mode, Failure::ClosedByProvider) {
            let _ = tx.send(StreamEvent::Error {
                message: Message::assistant(
                    vec![],
                    StopReason::Error,
                    "mock",
                    "mock",
                    Usage::default(),
                )
                .with_error_message("provider closed it"),
            });
        }
        Err(ProviderError::Network("stream cut".into()))
    }
}

fn failing_config(
    failures: usize,
    mode: Failure,
    max_retries: usize,
    delay_ms: u64,
) -> AgentLoopConfig {
    let mut config = AgentLoopConfig::new(
        std::sync::Arc::new(FailingProvider {
            attempts: std::sync::atomic::AtomicUsize::new(0),
            failures,
            mode,
            inner: MockProvider::text("final answer"),
        }),
        "mock",
    );
    config.api_key = "test".into();
    config.retry_config = yoagent::RetryConfig {
        max_retries,
        initial_delay_ms: delay_ms,
        backoff_multiplier: 1.0,
        max_delay_ms: delay_ms,
    };
    config
}

/// The assistant message lifecycle seen by consumers, one entry per event:
/// "start", "delta:<text>", "end:<stop reason>:<error message>", and
/// "retry:<attempt>/<max attempts>".
fn assistant_lifecycle(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageStart {
                message: AgentMessage::Llm(Message::Assistant { .. }),
            } => Some("start".to_string()),
            AgentEvent::MessageUpdate {
                delta: StreamDelta::Text { delta },
                ..
            } => Some(format!("delta:{delta}")),
            AgentEvent::MessageEnd {
                message:
                    AgentMessage::Llm(Message::Assistant {
                        stop_reason,
                        error_message,
                        ..
                    }),
            } => Some(format!(
                "end:{stop_reason:?}:{}",
                error_message.clone().unwrap_or_default()
            )),
            AgentEvent::ProviderRetry {
                attempt,
                max_attempts,
                ..
            } => Some(format!("retry:{attempt}/{max_attempts}")),
            _ => None,
        })
        .collect()
}

async fn run_failing(config: &AgentLoopConfig) -> (Vec<String>, Vec<AgentMessage>) {
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let new_messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("hi"))],
        &mut context,
        config,
        tx,
        CancellationToken::new(),
    )
    .await;
    (assistant_lifecycle(&collect_events(rx)), new_messages)
}

fn closing(n: usize, of: usize) -> String {
    format!("end:Error:attempt {n} of {of} failed and will be retried: Network error: stream cut")
}

/// The sequence two failed `Partial` attempts and a success must produce.
fn two_partial_failures_then_success() -> Vec<String> {
    vec![
        "start".into(),
        "delta:partial-0".into(),
        closing(1, 4),
        "retry:1/4".into(),
        "start".into(),
        "delta:partial-1".into(),
        closing(2, 4),
        "retry:2/4".into(),
        "start".into(),
        "delta:final answer".into(),
        "end:Stop:".into(),
    ]
}

/// Every failed attempt's partial output is forwarded (deterministically,
/// whatever the scheduler), closed by a `MessageEnd` with
/// `StopReason::Error`, and marked as retried by `ProviderRetry`, so
/// consumers can discard it and need not mistake it for the turn's result.
#[tokio::test]
async fn failed_attempts_are_forwarded_completely_closed_and_marked_as_retried() {
    let (lifecycle, new_messages) = run_failing(&failing_config(2, Failure::Partial, 3, 1)).await;
    assert_eq!(lifecycle, two_partial_failures_then_success());
    // History holds only the successful answer, not the failed attempts.
    assert_eq!(new_messages.len(), 2);
}

/// The same on a multi-threaded runtime, where the old abort let a
/// scheduler-dependent subset of the failed attempt's events through (the
/// race this fix removes; it reproduced in most runs). Repeated, because a
/// race shows up only some of the time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_attempts_are_deterministic_on_a_multi_threaded_runtime() {
    for _ in 0..20 {
        let (lifecycle, _) = run_failing(&failing_config(2, Failure::Partial, 3, 1)).await;
        assert_eq!(lifecycle, two_partial_failures_then_success());
    }
}

/// An attempt that fails before streaming anything opened no message, so it
/// gets no closing `MessageEnd` — only the `ProviderRetry`.
#[tokio::test]
async fn an_attempt_that_failed_before_starting_is_not_closed() {
    let (lifecycle, _) = run_failing(&failing_config(1, Failure::BeforeStart, 3, 1)).await;
    assert_eq!(
        lifecycle,
        ["retry:1/4", "start", "delta:final answer", "end:Stop:"]
    );
}

/// A provider that closed its own attempt with `StreamEvent::Error` is not
/// closed a second time.
#[tokio::test]
async fn an_attempt_the_provider_closed_is_not_closed_again() {
    let (lifecycle, _) = run_failing(&failing_config(1, Failure::ClosedByProvider, 3, 1)).await;
    assert_eq!(
        lifecycle,
        [
            "start",
            "delta:partial-0",
            "end:Error:provider closed it",
            "retry:1/4",
            "start",
            "delta:final answer",
            "end:Stop:",
        ]
    );
}

/// When retries run out, the last attempt's message is closed with the very
/// error message the turn returns, and no `ProviderRetry` follows it.
#[tokio::test]
async fn an_exhausted_retry_closes_the_last_attempt_with_the_returned_error() {
    let (lifecycle, new_messages) = run_failing(&failing_config(10, Failure::Partial, 1, 1)).await;
    assert_eq!(
        lifecycle,
        [
            "start",
            "delta:partial-0",
            &closing(1, 2),
            "retry:1/2",
            "start",
            "delta:partial-1",
            "end:Error:Network error: stream cut",
        ],
    );
    let returned = new_messages.iter().rev().find_map(|m| match m {
        AgentMessage::Llm(Message::Assistant { error_message, .. }) => error_message.clone(),
        _ => None,
    });
    assert_eq!(returned.as_deref(), Some("Network error: stream cut"));
}

/// `ProviderRetry` carries the error and the delay the loop then waits:
/// the jittered backoff (±20% of 100 ms here), not the configured base.
#[tokio::test]
async fn provider_retry_reports_the_error_and_the_delay() {
    let config = failing_config(1, Failure::Partial, 3, 100);
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("hi"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let retries: Vec<_> = collect_events(rx)
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::ProviderRetry {
                attempt,
                max_attempts,
                error,
                delay_ms,
                ..
            } => Some((attempt, max_attempts, error, delay_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(retries.len(), 1, "{retries:?}");
    let (attempt, max_attempts, error, delay_ms) = &retries[0];
    assert_eq!(
        (*attempt, *max_attempts, error.as_str()),
        (1, 4, "Network error: stream cut")
    );
    assert!((80..=120).contains(delay_ms), "delay_ms = {delay_ms}");
}

/// Cancelling during the backoff ends the turn at once, as aborted (not a
/// failure: `on_error` is not called), without the announced attempt.
#[tokio::test]
async fn cancelling_during_the_backoff_aborts_the_turn_without_retrying() {
    let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = errors.clone();
    let mut config = failing_config(10, Failure::Partial, 3, 60_000);
    config.on_error = Some(std::sync::Arc::new(move |e: &str| {
        seen.lock().unwrap().push(e.to_string())
    }));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let canceller = cancel.clone();
    let (events_tx, events_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            if matches!(e, AgentEvent::ProviderRetry { .. }) {
                canceller.cancel();
            }
            events.push(e);
        }
        let _ = events_tx.send(events);
    });
    let started = std::time::Instant::now();
    let new_messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("hi"))],
        &mut context,
        &config,
        tx,
        cancel,
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the 60 s backoff was not interrupted"
    );
    // No second attempt after the cancel. The aborted message that ends the
    // turn was never streamed, so it is announced on its own (#243): a
    // consumer rebuilding the transcript from events sees what the history
    // holds.
    let lifecycle = assistant_lifecycle(&events_rx.await.unwrap());
    assert_eq!(
        lifecycle,
        [
            "start",
            "delta:partial-0",
            &closing(1, 4),
            "retry:1/4",
            "start",
            "end:Aborted:Cancelled",
        ],
    );
    let last = new_messages.iter().rev().find_map(|m| match m {
        AgentMessage::Llm(Message::Assistant { stop_reason, .. }) => Some(stop_reason.clone()),
        _ => None,
    });
    assert_eq!(last, Some(StopReason::Aborted));
    assert!(errors.lock().unwrap().is_empty(), "{:?}", errors.lock());
}

// ---------------------------------------------------------------------------
// Mutation-testing gaps (#198): token limit sum, after_turn usage, tracker
// anchor, growth average, steering skips, tool-call deltas.
// ---------------------------------------------------------------------------

/// The token limit counts every usage field once: input + output +
/// cache_read + cache_write (100 a turn here), so a 150-token limit allows a
/// second request and stops before a third.
#[tokio::test]
async fn execution_limit_sums_all_four_usage_fields() {
    let provider = std::sync::Arc::new(UsageProvider {
        usage: Usage {
            input: 10,
            output: 20,
            cache_read: 30,
            cache_write: 40,
            total_tokens: 100,
        },
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let provider_for_config: std::sync::Arc<dyn StreamProvider> = provider.clone();
    let mut config = AgentLoopConfig::new(provider_for_config, "usage-test");
    config.api_key = "test".into();
    config.get_follow_up_messages = Some(Box::new(|| {
        vec![AgentMessage::Llm(Message::user("follow up"))]
    }));
    config.execution_limits = Some(
        ExecutionLimits::default()
            .with_max_turns(20)
            .with_max_total_tokens(150)
            .with_max_duration(std::time::Duration::from_secs(60)),
    );
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(
        provider.calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "100 tokens a turn: under 150 after one, over it after two"
    );
}

/// `after_turn` gets the turn's own usage, not a default.
#[tokio::test]
async fn after_turn_receives_the_turns_usage() {
    let usage = Usage {
        input: 7,
        output: 3,
        ..Default::default()
    };
    let provider = MockProvider::new(vec![MockResponse::TextWithUsage(
        "done".into(),
        usage.clone(),
    )]);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Usage>::new()));
    let sink = seen.clone();
    let mut config = make_config(provider);
    config.after_turn = Some(std::sync::Arc::new(move |_msgs, usage| {
        sink.lock().unwrap().push(usage.clone());
    }));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!((seen[0].input, seen[0].output), (7, 3));
}

/// Records the whole config and history each compact call receives; never
/// modifies messages.
struct FullRecordingCompaction {
    calls: std::sync::Mutex<Vec<(yoagent::context::ContextConfig, Vec<AgentMessage>)>>,
}

impl yoagent::CompactionStrategy for FullRecordingCompaction {
    fn compact(
        &self,
        messages: Vec<AgentMessage>,
        config: &yoagent::context::ContextConfig,
    ) -> Vec<AgentMessage> {
        self.calls
            .lock()
            .unwrap()
            .push((config.clone(), messages.clone()));
        messages
    }
}

/// Three turns, each adding a ~1000-token follow-up, against 5010 tokens of
/// real usage per response.
async fn run_growth_loop(
    headroom_turns: Option<usize>,
) -> Vec<(yoagent::context::ContextConfig, Vec<AgentMessage>)> {
    let provider = std::sync::Arc::new(UsageProvider {
        usage: Usage {
            input: 5000,
            output: 10,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 5010,
        },
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let strategy = std::sync::Arc::new(FullRecordingCompaction {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let mut config = AgentLoopConfig::new(provider, "usage-test");
    config.api_key = "test".into();
    config.get_follow_up_messages = Some(Box::new(|| {
        vec![AgentMessage::Llm(Message::user("x".repeat(4000)))]
    }));
    config.context_config = Some(yoagent::context::ContextConfig {
        max_context_tokens: 40_000,
        system_prompt_tokens: 0,
        keep_recent: 1,
        keep_first: 1,
        compact_target_ratio: 0.95,
        compact_headroom_turns: headroom_turns,
        ..Default::default()
    });
    config.compaction_strategy = Some(strategy.clone());
    config.execution_limits = Some(
        ExecutionLimits::default()
            .with_max_turns(3)
            .with_max_total_tokens(1_000_000)
            .with_max_duration(std::time::Duration::from_secs(60)),
    );
    config.retry_config = yoagent::RetryConfig::none();
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let calls = strategy.calls.lock().unwrap().clone();
    calls
}

/// Real usage is anchored on the assistant message that reported it: the
/// follow-up appended after it is estimated on top, so the measured overhead
/// is usage minus the messages up to and including that response.
#[tokio::test]
async fn calibration_anchors_usage_on_the_reporting_message() {
    let calls = run_growth_loop(None).await;
    assert!(calls.len() >= 2, "{} compaction calls", calls.len());
    let (config, messages) = &calls[1];
    // [start, response, follow-up]: the response carried 5010 tokens of usage.
    assert_eq!(messages.len(), 3);
    let anchored = yoagent::context::total_tokens(&messages[..2]);
    assert!(
        yoagent::context::message_tokens(&messages[2]) > 500,
        "the follow-up must weigh enough to tell the anchors apart"
    );
    assert_eq!(config.max_context_tokens, 40_000 - (5010 - anchored));
}

/// The headroom policy reads the AVERAGE growth per turn: by the third turn
/// two samples were taken, and the ratio is derived from their mean.
#[tokio::test]
async fn headroom_ratio_uses_the_average_growth_per_turn() {
    let calls = run_growth_loop(Some(2)).await;
    assert_eq!(calls.len(), 3, "one compaction call per turn");
    let tokens: Vec<usize> = calls
        .iter()
        .map(|(_, m)| yoagent::context::total_tokens(m))
        .collect();
    let average = (tokens[2] - tokens[0]) as f64 / 2.0;
    let (config, _) = &calls[2];
    let expected = yoagent::context::ContextConfig {
        compact_target_ratio: 0.95,
        ..config.clone()
    }
    .effective_target_ratio(average);
    assert!(
        expected < 0.95 && expected > 0.5,
        "the derived ratio must not be clamped: {expected}"
    );
    assert_eq!(config.compact_target_ratio, expected, "tokens {tokens:?}");
}

/// A tool that counts its executions, for steering on what has run.
struct RunCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[async_trait::async_trait]
impl AgentTool for RunCounter {
    fn name(&self) -> &str {
        "counting_tool"
    }
    fn label(&self) -> &str {
        "Counting"
    }
    fn description(&self) -> &str {
        "Counts its runs"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ToolResult {
            content: vec![Content::Text { text: "ran".into() }],
            details: serde_json::Value::Null,
        })
    }
}

/// Runs `calls` calls of `counting_tool` under `strategy`, steering once as
/// soon as `steer_after` of them have run. Returns (executed, result ids).
async fn steer_mid_calls(
    strategy: ToolExecutionStrategy,
    calls: usize,
    steer_after: usize,
) -> (usize, Vec<String>) {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(
            (0..calls)
                .map(|_| MockToolCall {
                    provider_metadata: None,
                    name: "counting_tool".into(),
                    arguments: serde_json::json!({}),
                })
                .collect(),
        ),
        MockResponse::Text("done".into()),
    ]);
    let ran = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut config = make_config(provider);
    config.tool_execution = strategy;
    let seen = ran.clone();
    let steered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    config.get_steering_messages = Some(Box::new(move || {
        if seen.load(std::sync::atomic::Ordering::SeqCst) >= steer_after
            && !steered.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            vec![AgentMessage::Llm(Message::user("steer"))]
        } else {
            Vec::new()
        }
    }));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: vec![Box::new(RunCounter(ran.clone()))],
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let new_messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("start"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let ids = new_messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Llm(Message::ToolResult { tool_call_id, .. }) => {
                Some(tool_call_id.clone())
            }
            _ => None,
        })
        .collect();
    (ran.load(std::sync::atomic::Ordering::SeqCst), ids)
}

fn assert_one_result_per_call(ids: &[String], calls: usize) {
    let mut unique = ids.to_vec();
    unique.sort();
    unique.dedup();
    assert_eq!(ids.len(), calls, "one result per call: {ids:?}");
    assert_eq!(unique.len(), calls, "{ids:?}");
}

/// A steer after the first batch of two skips only the two calls that did
/// not run: the skip starts at (batch + 1) × size.
#[tokio::test]
async fn batched_steer_skips_only_the_unstarted_batches() {
    let (ran, ids) = steer_mid_calls(ToolExecutionStrategy::Batched { size: 2 }, 4, 2).await;
    assert_eq!(ran, 2, "the second batch must not run");
    assert_one_result_per_call(&ids, 4);
}

/// A steer after the first sequential call skips the calls after it, not the
/// one that ran.
#[tokio::test]
async fn sequential_steer_skips_only_the_calls_after_it() {
    let (ran, ids) = steer_mid_calls(ToolExecutionStrategy::Sequential, 3, 1).await;
    assert_eq!(ran, 1, "the calls after the steer must not run");
    assert_one_result_per_call(&ids, 3);
}

/// Streams a tool call's arguments as deltas.
struct ToolCallDeltaProvider;

#[async_trait::async_trait]
impl StreamProvider for ToolCallDeltaProvider {
    async fn stream(
        &self,
        _config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Message, ProviderError> {
        let message = Message::assistant(
            vec![Content::Text { text: "ok".into() }],
            StopReason::Stop,
            "mock",
            "mock",
            Usage::default(),
        );
        let _ = tx.send(StreamEvent::Start);
        for delta in ["{\"pa", "th\": 1}"] {
            let _ = tx.send(StreamEvent::ToolCallDelta {
                content_index: 0,
                delta: delta.into(),
            });
        }
        let _ = tx.send(StreamEvent::Done {
            message: message.clone(),
        });
        Ok(message)
    }
}

/// Tool-call argument deltas reach the consumer as `MessageUpdate`s, in order.
#[tokio::test]
async fn tool_call_deltas_are_forwarded_as_message_updates() {
    let mut config = make_config(MockProvider::text("unused"));
    config.provider = std::sync::Arc::new(ToolCallDeltaProvider);
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    agent_loop(
        vec![AgentMessage::Llm(Message::user("go"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let deltas: Vec<String> = collect_events(rx)
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::MessageUpdate {
                delta: StreamDelta::ToolCallDelta { delta },
                ..
            } => Some(delta),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["{\"pa", "th\": 1}"]);
}

/// Run one prompt against a provider that is rate limited once with
/// `retry_after_ms`, under `max_retry_after`; returns the run's messages and
/// how many requests the provider got.
async fn rate_limited_once(
    retry_after_ms: Option<u64>,
    max_retry_after: Option<std::time::Duration>,
) -> (Vec<AgentMessage>, Vec<AgentEvent>, usize) {
    let provider = std::sync::Arc::new(FailThenSucceedProvider {
        fail_count: std::sync::atomic::AtomicUsize::new(0),
        max_failures: 1,
        error: ProviderError::RateLimited { retry_after_ms },
        inner: MockProvider::text("after the wait"),
    });
    let mut config = AgentLoopConfig::new(provider.clone(), "mock");
    config.api_key = "test".into();
    config.retry_config = yoagent::RetryConfig {
        max_retries: 3,
        initial_delay_ms: 1,
        backoff_multiplier: 1.0,
        max_delay_ms: 5,
    };
    config.max_retry_after = max_retry_after;
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("hi"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let calls = provider
        .fail_count
        .load(std::sync::atomic::Ordering::SeqCst);
    (messages, collect_events(rx), calls)
}

/// A server asking to wait an hour, under a one-minute maximum: the turn
/// fails at once, saying why, instead of clamping the wait and retrying.
#[tokio::test]
async fn a_requested_wait_over_max_retry_after_fails_the_turn_at_once() {
    let (messages, events, calls) =
        rate_limited_once(Some(3_600_000), Some(std::time::Duration::from_secs(60))).await;
    assert_eq!(calls, 1, "not retried");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ProviderRetry { .. })),
        "no retry announced"
    );
    let Some(AgentMessage::Llm(Message::Assistant {
        stop_reason,
        error_message,
        ..
    })) = messages.last()
    else {
        panic!("expected an assistant message: {messages:?}");
    };
    assert_eq!(*stop_reason, StopReason::Error);
    let error = error_message.as_deref().unwrap();
    assert!(
        error.contains("the server asked to wait 3600.0s, longer than the 60.0s allowed"),
        "{error}"
    );
    assert!(error.contains("Rate limited"), "{error}");
    assert!(error.contains("max_retry_after"), "{error}");
    // The wait is said once, not again as "retry after 3600000ms".
    assert!(!error.contains("3600000"), "{error}");
}

/// A wait within the maximum, a rate limit naming no wait, and no maximum
/// at all are all retried as before.
#[tokio::test]
async fn waits_within_max_retry_after_are_retried() {
    let minute = Some(std::time::Duration::from_secs(60));
    for (retry_after_ms, max) in [
        (Some(10), minute),
        // The boundary: a wait equal to the maximum is retried.
        (Some(60_000), minute),
        (None, minute),
        (Some(3_600_000), None),
    ] {
        let (messages, _, calls) = rate_limited_once(retry_after_ms, max).await;
        assert_eq!(calls, 2, "{retry_after_ms:?} under {max:?}");
        let Some(AgentMessage::Llm(Message::Assistant { stop_reason, .. })) = messages.last()
        else {
            panic!("expected an assistant message");
        };
        assert_eq!(*stop_reason, StopReason::Stop, "{retry_after_ms:?}");
    }
}

/// Fails with each scripted error in turn, then answers.
struct ErrorsThenText {
    errors: std::sync::Mutex<std::collections::VecDeque<ProviderError>>,
    calls: std::sync::atomic::AtomicUsize,
    inner: MockProvider,
}

#[async_trait::async_trait]
impl StreamProvider for ErrorsThenText {
    async fn stream(
        &self,
        config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<yoagent::Message, ProviderError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let next = self.errors.lock().unwrap().pop_front();
        match next {
            Some(error) => Err(error),
            None => self.inner.stream(config, tx, cancel).await,
        }
    }
}

/// Runs one prompt against a provider that fails with `errors` in turn and
/// then answers, under `configure`d retry settings (defaults: one retry,
/// 300 ms backoff capped at 500 ms); returns the run's last assistant message
/// (stop reason, error text), every `ProviderRetry` as (attempt,
/// max_attempts, delay_ms), and how many requests the provider got.
async fn run_through_errors(
    errors: Vec<ProviderError>,
    configure: impl FnOnce(&mut AgentLoopConfig),
) -> (StopReason, Option<String>, Vec<(usize, usize, u64)>, usize) {
    let provider = std::sync::Arc::new(ErrorsThenText {
        errors: std::sync::Mutex::new(errors.into()),
        calls: std::sync::atomic::AtomicUsize::new(0),
        inner: MockProvider::text("answered"),
    });
    let mut config = AgentLoopConfig::new(provider.clone(), "mock");
    config.api_key = "test".into();
    config.retry_config = yoagent::RetryConfig {
        max_retries: 1,
        initial_delay_ms: 300,
        backoff_multiplier: 1.0,
        max_delay_ms: 500,
    };
    configure(&mut config);
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("hi"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let Some(AgentMessage::Llm(Message::Assistant {
        stop_reason,
        error_message,
        ..
    })) = messages.last()
    else {
        panic!("expected an assistant message: {messages:?}");
    };
    let retries = collect_events(rx)
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::ProviderRetry {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => Some((attempt, max_attempts, delay_ms)),
            _ => None,
        })
        .collect();
    let calls = provider.calls.load(std::sync::atomic::Ordering::SeqCst);
    (stop_reason.clone(), error_message.clone(), retries, calls)
}

fn rate_limited(retry_after_ms: Option<u64>) -> ProviderError {
    ProviderError::RateLimited { retry_after_ms }
}

/// `n` rate limits, each naming the same wait (or none).
fn rate_limits(n: usize, retry_after_ms: Option<u64>) -> Vec<ProviderError> {
    (0..n).map(|_| rate_limited(retry_after_ms)).collect()
}

/// #499: under `rate_limit_window`, rate limits are bounded by time, not by
/// `max_retries` (1 here), and a wait the server names is made in full
/// rather than capped at `max_delay_ms` (500 ms here).
#[tokio::test(start_paused = true)]
async fn a_rate_limit_window_outlasts_max_retries_and_waits_as_asked() {
    let started = tokio::time::Instant::now();
    let (stop, _, retries, calls) = run_through_errors(rate_limits(6, Some(20_000)), |config| {
        config.rate_limit_window = Some(std::time::Duration::from_secs(300));
    })
    .await;
    assert_eq!(stop, StopReason::Stop);
    assert_eq!(calls, 7, "six rate limits, then the answer");
    assert_eq!(
        retries,
        (1..=6).map(|n| (n, n + 1, 20_000)).collect::<Vec<_>>(),
        "each wait as the server asked; one more attempt is all that is announced"
    );
    assert_eq!(started.elapsed(), std::time::Duration::from_secs(120));
}

/// Without the setting nothing changes: the second rate limit uses up
/// `max_retries`, and the named wait is capped at `max_delay_ms`.
#[tokio::test(start_paused = true)]
async fn without_a_rate_limit_window_rate_limits_share_max_retries() {
    let (stop, error, retries, calls) =
        run_through_errors(rate_limits(6, Some(20_000)), |_| {}).await;
    assert_eq!(stop, StopReason::Error);
    assert_eq!(calls, 2);
    assert_eq!(retries, [(1, 2, 500)]);
    let error = error.unwrap();
    assert!(error.contains("Rate limited"), "{error}");
    assert!(!error.contains("not retried"), "{error}");
}

/// A named wait that does not fit what is left of the window ends the turn
/// at once, saying so, instead of waiting less than the server asked.
#[tokio::test(start_paused = true)]
async fn a_wait_that_does_not_fit_the_rate_limit_window_fails_the_turn() {
    let (stop, error, retries, calls) =
        run_through_errors(rate_limits(6, Some(20_000)), |config| {
            config.rate_limit_window = Some(std::time::Duration::from_secs(30));
        })
        .await;
    assert_eq!(stop, StopReason::Error);
    assert_eq!(calls, 2, "one wait fits; the second would pass the window");
    assert_eq!(retries, [(1, 2, 20_000)]);
    let error = error.unwrap();
    assert!(
        error.contains(
            "the server asked to wait 20.0s, longer than the 10.0s left of the 30.0s allowed \
             by rate_limit_window; not retried"
        ),
        "{error}"
    );
}

/// A rate limit naming no wait — or a wait of zero — backs off by
/// `RetryConfig` until the window is used up, then fails saying so.
#[tokio::test(start_paused = true)]
async fn an_unnamed_rate_limit_backs_off_until_the_window_is_used_up() {
    for wait in [None, Some(0)] {
        let (stop, error, retries, calls) = run_through_errors(rate_limits(100, wait), |config| {
            config.rate_limit_window = Some(std::time::Duration::from_millis(2000));
        })
        .await;
        assert_eq!(stop, StopReason::Error, "{wait:?}");
        // 300 ms ± 20% per wait, the last one cut to what is left of 2 s.
        assert!((7..=10).contains(&calls), "{wait:?}: {calls} requests");
        assert_eq!(retries.len(), calls - 1, "{wait:?}");
        assert!(
            retries
                .iter()
                .all(|(_, _, delay)| (1..=360).contains(delay)),
            "{wait:?}: {retries:?}"
        );
        assert_eq!(
            retries.iter().map(|(_, _, delay)| delay).sum::<u64>(),
            2000,
            "{wait:?}: the waits add up to the window: {retries:?}"
        );
        let error = error.unwrap();
        assert!(
            error.contains(&format!(
                "Rate limited: still rate limited after {calls} attempts and the 2.0s allowed \
                 by rate_limit_window"
            )) && !error.contains("not retried"),
            "{error}"
        );
    }
}

/// With a window, `max_retries` counts network errors only: rate limits
/// before them do not use it up, and it still ends the turn.
#[tokio::test(start_paused = true)]
async fn network_errors_keep_their_own_count_under_a_rate_limit_window() {
    let network = || ProviderError::Network("connection reset".into());
    let window = |config: &mut AgentLoopConfig| {
        config.rate_limit_window = Some(std::time::Duration::from_secs(300));
    };
    let counts = |retries: &[(usize, usize, u64)]| -> Vec<(usize, usize)> {
        retries.iter().map(|r| (r.0, r.1)).collect()
    };

    // Three rate limits, then the one network retry `max_retries` allows.
    let mut errors = rate_limits(3, Some(1_000));
    errors.push(network());
    let (stop, _, retries, calls) = run_through_errors(errors, window).await;
    assert_eq!(stop, StopReason::Stop);
    assert_eq!(calls, 5);
    // The network retry is announced with what is left: this attempt (the
    // 4th) and one more. Its delay is the backoff, 300 ms ± 20%.
    assert_eq!(retries[..3], [(1, 2, 1_000), (2, 3, 1_000), (3, 4, 1_000)]);
    assert_eq!(counts(&retries), [(1, 2), (2, 3), (3, 4), (4, 5)]);
    assert!((240..=360).contains(&retries[3].2), "{retries:?}");

    // A second network error is one too many, window or not.
    let (stop, error, retries, calls) = run_through_errors(
        vec![network(), rate_limited(Some(1_000)), network()],
        window,
    )
    .await;
    assert_eq!(stop, StopReason::Error);
    assert_eq!(calls, 3);
    assert_eq!(counts(&retries), [(1, 2), (2, 3)]);
    assert!(error.unwrap().contains("connection reset"));

    // More network retries allowed: each is announced with the attempts made
    // plus the retries left, rate limits in between not counted.
    let (stop, _, retries, calls) = run_through_errors(
        vec![
            rate_limited(Some(1_000)),
            network(),
            rate_limited(Some(1_000)),
            network(),
        ],
        |config| {
            window(config);
            config.retry_config.max_retries = 3;
        },
    )
    .await;
    assert_eq!(stop, StopReason::Stop);
    assert_eq!(calls, 5);
    assert_eq!(counts(&retries), [(1, 2), (2, 5), (3, 4), (4, 6)]);

    // No network retries at all (`RetryConfig::none()`): rate limits are
    // still waited out, since the window is their budget.
    let (stop, _, _, calls) = run_through_errors(rate_limits(2, Some(1_000)), |config| {
        window(config);
        config.retry_config = yoagent::RetryConfig::none();
    })
    .await;
    assert_eq!(stop, StopReason::Stop);
    assert_eq!(calls, 3);
}

/// A wait exactly as long as what is left of the window fits. The window
/// starts at the first rate limit, so 40 s has room for two 20 s waits when
/// the requests take no time, and the third rate limit finds nothing left.
#[tokio::test(start_paused = true)]
async fn a_wait_equal_to_what_is_left_of_the_rate_limit_window_is_made() {
    let (stop, error, retries, calls) =
        run_through_errors(rate_limits(6, Some(20_000)), |config| {
            config.rate_limit_window = Some(std::time::Duration::from_secs(40));
        })
        .await;
    assert_eq!(stop, StopReason::Error);
    assert_eq!(calls, 3);
    assert_eq!(retries, [(1, 2, 20_000), (2, 3, 20_000)]);
    let error = error.unwrap();
    assert!(
        error.contains("longer than the 0.0s left of the 40.0s"),
        "{error}"
    );

    // The same for a window of zero: nothing fits, named or not.
    for wait in [Some(1), None] {
        let (stop, error, retries, calls) = run_through_errors(rate_limits(2, wait), |config| {
            config.rate_limit_window = Some(std::time::Duration::ZERO);
        })
        .await;
        assert_eq!(stop, StopReason::Error, "{wait:?}");
        assert_eq!(calls, 1, "{wait:?}");
        assert!(retries.is_empty(), "{wait:?}");
        assert!(error.unwrap().contains("rate_limit_window"), "{wait:?}");
    }
}

/// An unnamed rate limit's backoff grows by `RetryConfig` with the number of
/// rate limits, is capped at `max_delay_ms`, and is never under 100 ms — a
/// config with no backoff must not re-send as fast as the server answers.
#[tokio::test(start_paused = true)]
async fn a_rate_limit_windows_backoff_grows_is_capped_and_has_a_floor() {
    let (stop, _, retries, _) = run_through_errors(rate_limits(4, None), |config| {
        config.rate_limit_window = Some(std::time::Duration::from_secs(300));
        config.retry_config = yoagent::RetryConfig {
            max_retries: 0,
            initial_delay_ms: 1_000,
            backoff_multiplier: 2.0,
            max_delay_ms: 4_000,
        };
    })
    .await;
    assert_eq!(stop, StopReason::Stop);
    let bands = [(800, 1_200), (1_600, 2_400), (3_200, 4_800), (3_200, 4_800)];
    assert_eq!(retries.len(), bands.len());
    for ((_, _, delay), (low, high)) in retries.iter().zip(bands) {
        assert!((low..=high).contains(delay), "{retries:?}");
    }

    let (stop, _, retries, calls) = run_through_errors(rate_limits(1_000, None), |config| {
        config.rate_limit_window = Some(std::time::Duration::from_secs(1));
        config.retry_config = yoagent::RetryConfig {
            max_retries: 0,
            initial_delay_ms: 0,
            backoff_multiplier: 2.0,
            max_delay_ms: 0,
        };
    })
    .await;
    assert_eq!(stop, StopReason::Error);
    assert_eq!(calls, 11, "ten 100 ms waits fill the second");
    assert!(retries.iter().all(|(_, _, delay)| *delay == 100));
}

/// Takes `latency` to answer each request, streams some text, then fails as
/// rate limited naming `wait_ms`.
struct SlowRateLimits {
    latency: std::time::Duration,
    wait_ms: u64,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl StreamProvider for SlowRateLimits {
    async fn stream(
        &self,
        _config: StreamConfig,
        tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<yoagent::Message, ProviderError> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(self.latency).await;
        let _ = tx.send(StreamEvent::Start);
        let _ = tx.send(StreamEvent::TextDelta {
            content_index: 0,
            delta: format!("partial-{call}"),
        });
        Err(rate_limited(Some(self.wait_ms)))
    }
}

/// The window is wall-clock time from the turn's first rate limit: the time
/// requests take counts (so not the sum of the waits), and time before the
/// first rate limit does not (so not from the turn's start). Also: under a
/// window, the failed attempt is closed without an "of M" — there is no
/// total — and its `ProviderRetry` announces one more attempt.
#[tokio::test(start_paused = true)]
async fn the_rate_limit_window_is_wall_clock_time_from_the_first_rate_limit() {
    let provider = std::sync::Arc::new(SlowRateLimits {
        latency: std::time::Duration::from_secs(8),
        wait_ms: 10_000,
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut config = AgentLoopConfig::new(provider.clone(), "mock");
    config.api_key = "test".into();
    config.rate_limit_window = Some(std::time::Duration::from_secs(30));
    let (lifecycle, messages) = run_failing(&config).await;
    // First rate limit at 8 s (window open until 38 s); wait to 18 s, answer
    // at 26 s: 12 s left, the wait fits; wait to 36 s, answer at 44 s:
    // nothing left. Counting only the waits would allow a third retry;
    // counting from the turn's start would allow one.
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    let closing = |n: usize| {
        format!(
            "end:Error:attempt {n} failed and will be retried: Rate limited, retry after 10000ms"
        )
    };
    assert_eq!(
        lifecycle[..8],
        [
            "start",
            "delta:partial-0",
            &closing(1),
            "retry:1/2",
            "start",
            "delta:partial-1",
            &closing(2),
            "retry:2/3",
        ],
        "{lifecycle:?}"
    );
    let Some(AgentMessage::Llm(Message::Assistant { error_message, .. })) = messages.last() else {
        panic!("expected an assistant message");
    };
    let error = error_message.as_deref().unwrap();
    assert!(
        error.contains("wait 10.0s, longer than the 0.0s left of the 30.0s"),
        "{error}"
    );
}

/// A long wait under a window is still interrupted by a cancel: the turn
/// ends aborted at once, not after the wait.
#[tokio::test(start_paused = true)]
async fn cancelling_during_a_rate_limit_window_wait_aborts_the_turn() {
    let provider = std::sync::Arc::new(ErrorsThenText {
        errors: std::sync::Mutex::new(rate_limits(3, Some(120_000)).into()),
        calls: std::sync::atomic::AtomicUsize::new(0),
        inner: MockProvider::text("never reached"),
    });
    let mut config = AgentLoopConfig::new(provider.clone(), "mock");
    config.api_key = "test".into();
    config.rate_limit_window = Some(std::time::Duration::from_secs(300));
    let failed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = failed.clone();
    config.on_error = Some(std::sync::Arc::new(move |_: &str| {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let canceller = cancel.clone();
    tokio::spawn(async move {
        while let Some(e) = rx.recv().await {
            if matches!(e, AgentEvent::ProviderRetry { .. }) {
                canceller.cancel();
            }
        }
    });
    let started = tokio::time::Instant::now();
    let messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("hi"))],
        &mut context,
        &config,
        tx,
        cancel,
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(120),
        "the wait was not interrupted"
    );
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let Some(AgentMessage::Llm(Message::Assistant { stop_reason, .. })) = messages.last() else {
        panic!("expected an assistant message");
    };
    assert_eq!(*stop_reason, StopReason::Aborted);
    assert_eq!(failed.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// `max_retry_after` still judges each wait first: a wait over it ends the
/// turn even though it would fit the window.
#[tokio::test(start_paused = true)]
async fn max_retry_after_applies_before_the_rate_limit_window() {
    let (stop, error, retries, calls) =
        run_through_errors(vec![rate_limited(Some(90_000))], |config| {
            config.rate_limit_window = Some(std::time::Duration::from_secs(300));
            config.max_retry_after = Some(std::time::Duration::from_secs(60));
        })
        .await;
    assert_eq!(stop, StopReason::Error);
    assert_eq!(calls, 1);
    assert!(retries.is_empty());
    assert!(error.unwrap().contains("max_retry_after"));
}

/// A retry, then a wait over the maximum: the second error ends the turn
/// after exactly one retry.
#[tokio::test]
async fn max_retry_after_applies_after_an_earlier_retry() {
    let provider = std::sync::Arc::new(ErrorsThenText {
        errors: std::sync::Mutex::new(
            [
                ProviderError::Network("connection reset".into()),
                ProviderError::RateLimited {
                    retry_after_ms: Some(3_600_000),
                },
            ]
            .into(),
        ),
        calls: std::sync::atomic::AtomicUsize::new(0),
        inner: MockProvider::text("never reached"),
    });
    let mut config = AgentLoopConfig::new(provider.clone(), "mock");
    config.api_key = "test".into();
    config.retry_config = yoagent::RetryConfig {
        max_retries: 3,
        initial_delay_ms: 1,
        backoff_multiplier: 1.0,
        max_delay_ms: 5,
    };
    config.max_retry_after = Some(std::time::Duration::from_secs(60));
    let mut context = AgentContext {
        system_prompt: "test".into(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let messages = agent_loop(
        vec![AgentMessage::Llm(Message::user("hi"))],
        &mut context,
        &config,
        tx,
        CancellationToken::new(),
    )
    .await;
    let events = collect_events(rx);
    assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    let retries = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ProviderRetry { .. }))
        .count();
    assert_eq!(retries, 1);
    let Some(AgentMessage::Llm(Message::Assistant {
        stop_reason,
        error_message,
        ..
    })) = messages.last()
    else {
        panic!("expected an assistant message");
    };
    assert_eq!(*stop_reason, StopReason::Error);
    let error = error_message.as_deref().unwrap();
    assert!(error.contains("asked to wait 3600.0s"), "{error}");
}

/// An abort for repetition answers the stuck response's calls with "Not
/// executed" results; those reach the event stream like every other
/// unexecuted call, so a transcript rebuilt from events has no unanswered
/// call and the turn's TurnEnd carries them.
#[tokio::test]
async fn a_loop_abort_reports_its_unexecuted_results_as_events() {
    let events = run_with_limits(
        repeat_call(12, serde_json::json!({"q": "same"})),
        yoagent::context::ExecutionLimits::default()
            .with_max_consecutive_identical_tool_calls(Some(3)),
    )
    .await;
    assert!(loop_events(&events).iter().any(|(_, _, aborted)| *aborted));

    // Every tool call the assistant made has an ending and a result message.
    let mut calls = Vec::new();
    let (mut ended, mut answered) = (Vec::new(), Vec::new());
    for e in &events {
        match e {
            AgentEvent::MessageEnd {
                message: AgentMessage::Llm(Message::Assistant { content, .. }),
            } => {
                for c in content {
                    if let Content::ToolCall { id, .. } = c {
                        calls.push(id.clone());
                    }
                }
            }
            AgentEvent::MessageEnd {
                message: AgentMessage::Llm(Message::ToolResult { tool_call_id, .. }),
            } => answered.push(tool_call_id.clone()),
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => ended.push(tool_call_id.clone()),
            _ => {}
        }
    }
    // The mock reuses call ids across turns, so compare counts: one ending
    // and one result message per call made.
    assert_eq!(ended.len(), calls.len(), "a call has no ToolExecutionEnd");
    assert_eq!(
        answered.len(),
        calls.len(),
        "a call has no result MessageEnd"
    );
    let last_turn = events
        .iter()
        .rev()
        .find_map(|e| match e {
            AgentEvent::TurnEnd { tool_results, .. } => Some(tool_results.len()),
            _ => None,
        })
        .unwrap();
    assert!(
        last_turn > 0,
        "the aborted turn's TurnEnd lists its results"
    );
}

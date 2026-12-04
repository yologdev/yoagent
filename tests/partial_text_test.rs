//! A turn that fails or is cancelled for good keeps the text it had already
//! streamed (#459): consumers showed it from the deltas, so the closing
//! message, `AgentEnd` and the history must hold it too.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use yoagent::provider::{
    MockProvider, ModelConfig, ProviderError, StreamConfig, StreamEvent, StreamProvider,
};
use yoagent::retry::RetryConfig;
use yoagent::*;

/// First call: streams `deltas`, then waits for the cancel and returns
/// `Cancelled` (or fails at once with an API error saying `fails_with`). Later calls record the
/// request's messages and answer "ok".
struct StreamsThenStops {
    calls: AtomicUsize,
    deltas: Vec<StreamEvent>,
    fails_with: Option<String>,
    seen: Arc<Mutex<Vec<Message>>>,
}

impl StreamsThenStops {
    fn new(deltas: Vec<StreamEvent>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            deltas,
            fails_with: None,
            seen: Arc::default(),
        }
    }
}

#[async_trait::async_trait]
impl StreamProvider for StreamsThenStops {
    async fn stream(
        &self,
        config: StreamConfig,
        tx: mpsc::UnboundedSender<StreamEvent>,
        cancel: CancellationToken,
    ) -> Result<Message, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
            *self.seen.lock().unwrap() = config.messages.clone();
            return MockProvider::text("ok").stream(config, tx, cancel).await;
        }
        let _ = tx.send(StreamEvent::Start);
        for delta in &self.deltas {
            let _ = tx.send(delta.clone());
        }
        match &self.fails_with {
            Some(error) => Err(ProviderError::Api(error.clone())),
            None => {
                cancel.cancelled().await;
                Err(ProviderError::Cancelled)
            }
        }
    }
}

fn text(content_index: usize, delta: &str) -> StreamEvent {
    StreamEvent::TextDelta {
        content_index,
        delta: delta.into(),
    }
}

fn no_retries() -> RetryConfig {
    RetryConfig {
        max_retries: 0,
        initial_delay_ms: 1,
        backoff_multiplier: 1.0,
        max_delay_ms: 1,
    }
}

/// The text blocks of an assistant message.
fn texts(message: &AgentMessage) -> Vec<String> {
    let AgentMessage::Llm(Message::Assistant { content, .. }) = message else {
        panic!("not an assistant message: {message:?}");
    };
    content
        .iter()
        .map(|c| match c {
            Content::Text { text } => text.clone(),
            other => panic!("only text is kept, got {other:?}"),
        })
        .collect()
}

fn stop_reason(message: &AgentMessage) -> StopReason {
    match message {
        AgentMessage::Llm(Message::Assistant { stop_reason, .. }) => stop_reason.clone(),
        other => panic!("not an assistant message: {other:?}"),
    }
}

/// Prompt, abort once `until` has streamed, and return every event.
async fn abort_after(agent: &mut Agent, until: &str) -> Vec<AgentEvent> {
    let mut rx = agent.prompt("go").await;
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        if let AgentEvent::MessageUpdate {
            delta: StreamDelta::Text { delta },
            ..
        } = &event
        {
            if delta == until {
                agent.abort();
            }
        }
        events.push(event);
    }
    agent.finish().await;
    events
}

fn last_assistant_end(events: &[AgentEvent]) -> AgentMessage {
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            AgentEvent::MessageEnd { message }
                if matches!(message, AgentMessage::Llm(Message::Assistant { .. })) =>
            {
                Some(message.clone())
            }
            _ => None,
        })
        .expect("an assistant MessageEnd")
}

#[tokio::test]
async fn an_aborted_message_keeps_the_text_already_streamed() {
    let provider = StreamsThenStops::new(vec![text(0, "NEW "), text(0, "ANSWER")]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock());
    let events = abort_after(&mut agent, "ANSWER").await;

    // In the closing event,
    let end = last_assistant_end(&events);
    assert_eq!(stop_reason(&end), StopReason::Aborted);
    assert_eq!(texts(&end), vec!["NEW ANSWER"]);
    // in the run's messages,
    let Some(AgentEvent::AgentEnd { messages, .. }) = events.last() else {
        panic!("the run ends with AgentEnd");
    };
    assert_eq!(texts(messages.last().unwrap()), vec!["NEW ANSWER"]);
    // and in the history.
    let last = agent.messages().last().unwrap();
    assert_eq!(stop_reason(last), StopReason::Aborted);
    assert_eq!(texts(last), vec!["NEW ANSWER"]);
}

#[tokio::test]
async fn the_next_request_carries_the_partial_answer() {
    let provider = StreamsThenStops::new(vec![text(0, "half an ans")]);
    let seen = provider.seen.clone();
    let mut agent = Agent::from_provider(provider, ModelConfig::mock());
    abort_after(&mut agent, "half an ans").await;

    let mut rx = agent.prompt("go on").await;
    while rx.recv().await.is_some() {}
    agent.finish().await;

    let seen = seen.lock().unwrap();
    let roles: Vec<&str> = seen.iter().map(|m| m.role()).collect();
    assert_eq!(roles, vec!["user", "assistant", "user"]);
    let Message::Assistant { content, .. } = &seen[1] else {
        unreachable!()
    };
    assert!(matches!(&content[..], [Content::Text { text }] if text == "half an ans"));
}

#[tokio::test]
async fn only_text_is_kept_one_block_per_content_index() {
    // Thinking has no signature yet and a tool call cut short cannot run;
    // a whitespace-only block is one Anthropic rejects.
    let provider = StreamsThenStops::new(vec![
        StreamEvent::ThinkingDelta {
            content_index: 0,
            delta: "hmm".into(),
        },
        text(3, "second"),
        text(1, "first"),
        text(2, " \n"),
        StreamEvent::ToolCallStart {
            content_index: 4,
            id: "t1".into(),
            name: "bash".into(),
        },
        StreamEvent::ToolCallDelta {
            content_index: 4,
            delta: "{\"comm".into(),
        },
        text(1, " block"),
    ]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock());
    abort_after(&mut agent, " block").await;
    assert_eq!(
        texts(agent.messages().last().unwrap()),
        vec!["first block", "second"]
    );
}

#[tokio::test]
async fn an_abort_before_any_text_leaves_the_empty_message() {
    let provider = StreamsThenStops::new(vec![text(0, "  ")]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock());
    abort_after(&mut agent, "  ").await;
    let last = agent.messages().last().unwrap();
    assert_eq!(stop_reason(last), StopReason::Aborted);
    assert_eq!(texts(last), vec![""]);
}

#[tokio::test]
async fn a_final_error_keeps_the_text_of_its_last_attempt_only() {
    // Every attempt streams the same text and fails; two are retried. The
    // message holds one attempt's text, not three.
    struct AlwaysFails;
    #[async_trait::async_trait]
    impl StreamProvider for AlwaysFails {
        async fn stream(
            &self,
            _config: StreamConfig,
            tx: mpsc::UnboundedSender<StreamEvent>,
            _cancel: CancellationToken,
        ) -> Result<Message, ProviderError> {
            let _ = tx.send(StreamEvent::Start);
            let _ = tx.send(text(0, "PARTIAL"));
            Err(ProviderError::Network("stream cut".into()))
        }
    }
    let mut agent =
        Agent::from_provider(AlwaysFails, ModelConfig::mock()).with_retry_config(RetryConfig {
            max_retries: 2,
            ..no_retries()
        });
    let mut rx = agent.prompt("go").await;
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event);
    }
    agent.finish().await;

    let last = agent.messages().last().unwrap();
    assert_eq!(stop_reason(last), StopReason::Error);
    assert_eq!(texts(last), vec!["PARTIAL"]);
    assert_eq!(texts(&last_assistant_end(&events)), vec!["PARTIAL"]);
    // A retried attempt's closing message holds none of it.
    let retried: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| {
            matches!(e, AgentEvent::MessageEnd { message }
            if matches!(message, AgentMessage::Llm(Message::Assistant { .. })))
        })
        .collect();
    assert_eq!(retried.len(), 3);
    for event in &retried[..2] {
        let AgentEvent::MessageEnd { message } = event else {
            unreachable!()
        };
        assert_eq!(texts(message), vec![""]);
    }
}

/// The terminal pattern: text streamed, the attempt failed, and the user
/// aborts on the `ProviderRetry`. The retry is never sent, so the failed
/// attempt is the turn's last one and its text stays.
#[tokio::test]
async fn an_abort_during_the_backoff_keeps_the_failed_attempts_text() {
    struct FailsOnce(AtomicUsize);
    #[async_trait::async_trait]
    impl StreamProvider for FailsOnce {
        async fn stream(
            &self,
            config: StreamConfig,
            tx: mpsc::UnboundedSender<StreamEvent>,
            cancel: CancellationToken,
        ) -> Result<Message, ProviderError> {
            if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
                return MockProvider::text("RETRIED")
                    .stream(config, tx, cancel)
                    .await;
            }
            let _ = tx.send(StreamEvent::Start);
            let _ = tx.send(text(0, "PARTIAL"));
            Err(ProviderError::Network("stream cut".into()))
        }
    }
    let mut agent = Agent::from_provider(FailsOnce(AtomicUsize::new(0)), ModelConfig::mock())
        .with_retry_config(RetryConfig {
            max_retries: 2,
            initial_delay_ms: 5_000,
            backoff_multiplier: 1.0,
            max_delay_ms: 5_000,
        });
    let mut rx = agent.prompt("go").await;
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        if matches!(event, AgentEvent::ProviderRetry { .. }) {
            agent.abort();
        }
        events.push(event);
    }
    agent.finish().await;

    let last = agent.messages().last().unwrap();
    assert_eq!(stop_reason(last), StopReason::Aborted);
    assert_eq!(texts(last), vec!["PARTIAL"]);
    // Two closing events: the failed attempt's (empty, it was to be retried)
    // and the turn's aborted message with the text.
    let ends: Vec<(StopReason, Vec<String>)> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageEnd { message }
                if matches!(message, AgentMessage::Llm(Message::Assistant { .. })) =>
            {
                Some((stop_reason(message), texts(message)))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        ends,
        vec![
            (StopReason::Error, vec![String::new()]),
            (StopReason::Aborted, vec!["PARTIAL".to_string()]),
        ]
    );
}

/// A retry that goes ahead discards the failed attempt's text for good: an
/// abort during the second attempt's backoff keeps the second's text only.
#[tokio::test]
async fn only_the_last_attempts_text_survives_an_abort_in_a_later_backoff() {
    struct Numbered(AtomicUsize);
    #[async_trait::async_trait]
    impl StreamProvider for Numbered {
        async fn stream(
            &self,
            _config: StreamConfig,
            tx: mpsc::UnboundedSender<StreamEvent>,
            _cancel: CancellationToken,
        ) -> Result<Message, ProviderError> {
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = tx.send(StreamEvent::Start);
            let _ = tx.send(text(0, &format!("attempt {n}")));
            Err(ProviderError::Network("stream cut".into()))
        }
    }
    let mut agent = Agent::from_provider(Numbered(AtomicUsize::new(0)), ModelConfig::mock())
        .with_retry_config(RetryConfig {
            // A short first backoff, a long second one for the abort to
            // land in.
            max_retries: 5,
            initial_delay_ms: 10,
            backoff_multiplier: 500.0,
            max_delay_ms: 5_000,
        });
    let mut rx = agent.prompt("go").await;
    let mut retries = 0;
    while let Some(event) = rx.recv().await {
        if matches!(event, AgentEvent::ProviderRetry { .. }) {
            retries += 1;
            if retries == 2 {
                agent.abort();
            }
        }
    }
    agent.finish().await;
    let last = agent.messages().last().unwrap();
    assert_eq!(stop_reason(last), StopReason::Aborted);
    assert_eq!(texts(last), vec!["attempt 2"]);
}

#[tokio::test]
async fn a_failure_with_no_retry_keeps_its_text_too() {
    let mut provider = StreamsThenStops::new(vec![text(0, "so far")]);
    provider.fails_with = Some("boom".into());
    let mut agent =
        Agent::from_provider(provider, ModelConfig::mock()).with_retry_config(no_retries());
    let mut rx = agent.prompt("go").await;
    while rx.recv().await.is_some() {}
    agent.finish().await;
    let last = agent.messages().last().unwrap();
    assert_eq!(stop_reason(last), StopReason::Error);
    assert_eq!(texts(last), vec!["so far"]);
    let AgentMessage::Llm(Message::Assistant { error_message, .. }) = last else {
        unreachable!()
    };
    assert!(error_message.as_deref().unwrap().contains("boom"));
}

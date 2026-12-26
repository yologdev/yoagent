//! Shared by the test binaries: a scripted model, and what a run produced.
#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use yoagent::provider::mock::{MockResponse, MockToolCall};
use yoagent::provider::{
    MockProvider, ModelConfig, ProviderError, StreamConfig, StreamEvent, StreamProvider,
};
use yoagent::*;

/// A mock model that records each request's messages.
struct Recording {
    inner: MockProvider,
    requests: Requests,
}

pub type Requests = Arc<Mutex<Vec<Vec<Message>>>>;

#[async_trait::async_trait]
impl StreamProvider for Recording {
    async fn stream(
        &self,
        config: StreamConfig,
        tx: mpsc::UnboundedSender<StreamEvent>,
        cancel: CancellationToken,
    ) -> Result<Message, ProviderError> {
        self.requests.lock().unwrap().push(config.messages.clone());
        self.inner.stream(config, tx, cancel).await
    }
}

/// The agent's own tool: answers its `text` argument.
struct Echo;

#[async_trait::async_trait]
impl AgentTool for Echo {
    fn name(&self) -> &str {
        "own_echo"
    }
    fn label(&self) -> &str {
        "own_echo"
    }
    fn description(&self) -> &str {
        "Echo a text"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {"text": {"type": "string"}}})
    }
    async fn execute(
        &self,
        params: serde_json::Value,
        _ctx: ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult {
            content: vec![Content::Text {
                text: params["text"].as_str().unwrap_or("(no text)").to_string(),
            }],
            details: serde_json::Value::Null,
        })
    }
}

pub fn call(name: &str, args: serde_json::Value) -> MockResponse {
    MockResponse::ToolCalls(vec![MockToolCall {
        name: name.into(),
        arguments: args,
        provider_metadata: None,
    }])
}

pub fn calls(list: &[(&str, serde_json::Value)]) -> MockResponse {
    MockResponse::ToolCalls(
        list.iter()
            .map(|(name, arguments)| MockToolCall {
                name: (*name).into(),
                arguments: arguments.clone(),
                provider_metadata: None,
            })
            .collect(),
    )
}

pub fn text(t: &str) -> MockResponse {
    MockResponse::Text(t.into())
}

/// An agent with the tool `own_echo` whose model answers `responses` in turn.
pub fn scripted(responses: Vec<MockResponse>) -> (Agent, Requests) {
    let requests = Requests::default();
    let provider = Recording {
        inner: MockProvider::new(responses),
        requests: requests.clone(),
    };
    let agent =
        Agent::from_provider(provider, ModelConfig::mock()).with_tools(vec![Box::new(Echo)]);
    (agent, requests)
}

pub async fn run(agent: &mut Agent, prompt: &str) -> Vec<AgentEvent> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.prompt_with_sender(prompt, tx).await;
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    events
}

pub fn texts(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Each tool call's result text and whether it was an error, in order.
pub fn tool_results(events: &[AgentEvent]) -> Vec<(String, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionEnd {
                result, is_error, ..
            } => Some((texts(&result.content), *is_error)),
            _ => None,
        })
        .collect()
}

/// How the run's last assistant message ended, and its error text.
pub fn final_assistant(events: &[AgentEvent]) -> (StopReason, Option<String>) {
    let Some(AgentEvent::AgentEnd { messages, .. }) = events.last() else {
        panic!("the run must end with AgentEnd: {events:?}");
    };
    messages
        .iter()
        .rev()
        .find_map(|m| match m {
            AgentMessage::Llm(Message::Assistant {
                stop_reason,
                error_message,
                ..
            }) => Some((stop_reason.clone(), error_message.clone())),
            _ => None,
        })
        .expect("an assistant message")
}

pub fn rejection(events: &[AgentEvent]) -> Option<String> {
    events.iter().find_map(|e| match e {
        AgentEvent::InputRejected { reason } => Some(reason.clone()),
        _ => None,
    })
}

pub fn user_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::User { content, .. } => Some(texts(content)),
            _ => None,
        })
        .collect()
}

/// Whether `program` can be run. With `YOAGENT_PLUGINS_REQUIRE_RUNTIMES`
/// set (CI), a missing one fails the test instead of skipping it.
pub fn have(program: &str) -> bool {
    let found = std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !found {
        assert!(
            std::env::var_os("YOAGENT_PLUGINS_REQUIRE_RUNTIMES").is_none(),
            "{program} is required (YOAGENT_PLUGINS_REQUIRE_RUNTIMES is set) but was not found"
        );
        eprintln!("SKIPPED: {program} is not installed");
    }
    found
}

/// The conformance plugin as a command: `node` or `python3`.
pub fn conformance_plugin(runtime: &str) -> tokio::process::Command {
    let file = match runtime {
        "node" => "conformance.mjs",
        _ => "conformance.py",
    };
    let mut command = tokio::process::Command::new(runtime);
    command.arg(format!(
        "{}/conformance/plugins/{file}",
        env!("CARGO_MANIFEST_DIR")
    ));
    command
}

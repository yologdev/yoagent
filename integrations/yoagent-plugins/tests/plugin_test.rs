//! Plugins in Node and Python, run through a real agent loop (mock model).
//! Needs `node` and `python3` on PATH.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use yoagent::provider::mock::{MockResponse, MockToolCall};
use yoagent::provider::{
    MockProvider, ModelConfig, ProviderError, StreamConfig, StreamEvent, StreamProvider,
};
use yoagent::*;
use yoagent_plugins::Plugin;

struct Recording {
    inner: MockProvider,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
}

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

struct Echo;

#[async_trait::async_trait]
impl AgentTool for Echo {
    fn name(&self) -> &str {
        "echo"
    }
    fn label(&self) -> &str {
        "echo"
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
                text: params["text"].as_str().unwrap_or_default().to_string(),
            }],
            details: serde_json::Value::Null,
        })
    }
}

fn call(name: &str, args: serde_json::Value) -> MockResponse {
    MockResponse::ToolCalls(vec![MockToolCall {
        name: name.into(),
        arguments: args,
        provider_metadata: None,
    }])
}

fn text(t: &str) -> MockResponse {
    MockResponse::Text(t.into())
}

type Requests = Arc<Mutex<Vec<Vec<Message>>>>;

fn scripted(responses: Vec<MockResponse>) -> (Agent, Requests) {
    let requests = Requests::default();
    let provider = Recording {
        inner: MockProvider::new(responses),
        requests: requests.clone(),
    };
    let agent =
        Agent::from_provider(provider, ModelConfig::mock()).with_tools(vec![Box::new(Echo)]);
    (agent, requests)
}

async fn run(agent: &mut Agent, prompt: &str) -> Vec<AgentEvent> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.prompt_with_sender(prompt, tx).await;
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    events
}

fn texts(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

fn tool_results(events: &[AgentEvent]) -> Vec<(String, bool)> {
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

fn final_assistant(events: &[AgentEvent]) -> (StopReason, Option<String>) {
    let Some(AgentEvent::AgentEnd { messages, .. }) = events.last() else {
        panic!("the run must end with AgentEnd");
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

fn user_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::User { content, .. } => Some(texts(content)),
            _ => None,
        })
        .collect()
}

fn plugin_path(file: &str) -> String {
    format!("{}/tests/plugins/{file}", env!("CARGO_MANIFEST_DIR"))
}

async fn node(file: &str, args: &[&str]) -> Plugin {
    let mut command = tokio::process::Command::new("node");
    command.arg(plugin_path(file)).args(args);
    Plugin::spawn(command).await.expect("the plugin starts")
}

/// A Node plugin's tool, policy (allow, modify, deny) and output filter.
#[tokio::test]
async fn a_node_plugin_offers_tools_and_judges_and_filters_calls() {
    let plugin = node("policy.mjs", &[]).await;
    assert_eq!(
        plugin.hooks(),
        [
            "after_tool",
            "before_model",
            "before_tool",
            "event",
            "input",
            "stop"
        ]
    );
    let (agent, _) = scripted(vec![
        call("shout", serde_json::json!({"text": "hello"})),
        call("echo", serde_json::json!({"text": "rewrite me"})),
        call("echo", serde_json::json!({"text": "the secret plan"})),
        call("echo", serde_json::json!({"text": "my password is x"})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    assert_eq!(
        tool_results(&events),
        [
            ("HELLO".to_string(), false),
            ("rewritten".to_string(), false),
            ("Tool call denied: it names a secret".to_string(), true),
            ("my [hidden] is x".to_string(), false),
        ]
    );
    assert_eq!(final_assistant(&events).0, StopReason::Stop);
}

/// The other hooks: a turn note, an input check, a verifier, events, and
/// the run's start and end.
#[tokio::test]
async fn a_node_plugin_notes_checks_input_and_verifies() {
    let plugin = node("policy.mjs", &[]).await;

    // The note reaches the request, not the history; the verifier sends the
    // run round once.
    let (agent, requests) = scripted(vec![text("unfinished"), text("all of it")]);
    let mut agent = agent.with_extension(plugin.clone());
    let events = run(&mut agent, "explain").await;
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "the verifier asked for one more turn");
    assert!(
        user_texts(&requests[0])[0].contains("Answer in one line."),
        "{:?}",
        user_texts(&requests[0])
    );
    assert!(
        user_texts(&requests[1])
            .iter()
            .any(|t| t.contains("Finish the answer.")),
        "{:?}",
        user_texts(&requests[1])
    );
    assert!(agent
        .messages()
        .iter()
        .all(|m| !format!("{m:?}").contains("Answer in one line.")));
    assert_eq!(final_assistant(&events).0, StopReason::Stop);

    // A rejected input starts no model request.
    let (agent, requests) = scripted(vec![text("never sent")]);
    let mut agent = agent.with_extension(plugin.clone());
    let events = run(&mut agent, "a forbidden thing").await;
    assert!(requests.lock().unwrap().is_empty());
    assert!(
        events.iter().any(
            |e| matches!(e, AgentEvent::InputRejected { reason } if reason.contains("not allowed"))
        ),
        "{events:?}"
    );

    // The plugin saw events and the earlier runs' starts and ends.
    let (agent, _) = scripted(vec![call("stats", serde_json::json!({})), text("ok")]);
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "stats").await;
    let stats: serde_json::Value = serde_json::from_str(&tool_results(&events)[0].0).unwrap();
    assert_eq!(stats["events"], true);
    assert_eq!(
        stats["runs"],
        serde_json::json!([
            "start:0",
            "end:completed",
            "start:0",
            "end:rejected",
            "start:0"
        ])
    );
}

/// The same contract from Python.
#[tokio::test]
async fn a_python_plugin_offers_tools_and_judges_and_filters_calls() {
    let mut command = tokio::process::Command::new("python3");
    command.arg(plugin_path("policy.py"));
    let plugin = Plugin::spawn(command).await.expect("the plugin starts");
    let (agent, _) = scripted(vec![
        call("count", serde_json::json!({"text": "one two three"})),
        call("echo", serde_json::json!({"text": "the secret plan"})),
        call("echo", serde_json::json!({"text": "my password is x"})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    assert_eq!(
        tool_results(&events),
        [
            ("3".to_string(), false),
            ("Tool call denied: it names a secret".to_string(), true),
            ("my [hidden] is x".to_string(), false),
        ]
    );
}

/// A policy that cannot answer denies the call. Required: the run fails.
/// Advisory: the call is still denied (a policy never fails open), and the
/// run goes on.
#[tokio::test]
async fn a_policy_that_cannot_answer_denies() {
    for how in ["exit", "throw", "garbage", "hang"] {
        for required in [true, false] {
            let plugin = node("broken.mjs", &[how])
                .await
                .with_hook_timeout(Duration::from_millis(400));
            let plugin = if required { plugin.required() } else { plugin };
            let (agent, _) = scripted(vec![
                call("echo", serde_json::json!({"text": "hi"})),
                text("done"),
            ]);
            let mut agent = agent.with_extension(plugin);
            let events = run(&mut agent, "go").await;
            let results = tool_results(&events);
            assert_eq!(results.len(), 1, "{how} required={required}: {results:?}");
            assert!(results[0].1, "{how} required={required}: the call ran");
            assert!(
                results[0].0.contains("could not judge this call"),
                "{how} required={required}: {results:?}"
            );
            let (stop, error) = final_assistant(&events);
            if required {
                assert_eq!(stop, StopReason::Error, "{how}: {error:?}");
                assert!(
                    error.as_deref().unwrap_or_default().contains("before_tool"),
                    "{how}: {error:?}"
                );
            } else {
                assert_eq!(stop, StopReason::Stop, "{how}: {error:?}");
            }
        }
    }
}

/// A program that is not a plugin is refused at start, with the reason.
#[tokio::test]
async fn a_program_that_is_not_a_plugin_is_refused() {
    let mut command = tokio::process::Command::new("node");
    command.args(["-e", "process.exit(0)"]);
    let error = Plugin::spawn(command)
        .await
        .err()
        .expect("refused")
        .to_string();
    assert!(error.contains("did not initialize"), "{error}");

    let error = Plugin::spawn(tokio::process::Command::new("no-such-program-here"))
        .await
        .err()
        .expect("refused")
        .to_string();
    assert!(error.contains("could not be started"), "{error}");
}

/// Cancelling the run cancels the plugin's tool call in the plugin.
#[tokio::test]
async fn a_cancelled_run_cancels_the_plugins_tool() {
    let plugin = node("policy.mjs", &[]).await;
    let (agent, _) = scripted(vec![call("slow_tool", serde_json::json!({})), text("done")]);
    let mut agent = agent.with_extension(plugin.clone());
    let mut rx = agent.prompt("go").await;
    // Wait until the tool is running, then cancel.
    while let Some(event) = rx.recv().await {
        if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
            break;
        }
    }
    agent.abort();
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        while rx.recv().await.is_some() {}
    })
    .await;
    assert!(finished.is_ok(), "the run did not end after the cancel");
    agent.finish().await;
    assert!(
        plugin.exited().is_none(),
        "the plugin outlives a cancelled call"
    );
}

/// The pi adapter written for the rutis bridge, run unchanged over this
/// protocol (no rutis): a real pi extension's tools, its `tool_call` policy
/// and its `tool_result` edits. Needs the pi packages installed beside the
/// adapter (`integrations/yoagent-rutis/plugins/pi`, `npm ci`); skipped
/// when they are not.
#[tokio::test]
async fn the_pi_adapter_runs_without_rutis() {
    let root = env!("CARGO_MANIFEST_DIR");
    let pi = format!("{root}/../yoagent-rutis/plugins/pi");
    if !std::path::Path::new(&format!("{pi}/node_modules/@earendil-works")).exists() {
        eprintln!("skipped: pi's packages are not installed");
        return;
    }
    let cwd = std::env::temp_dir().join(format!("yoagent-plugins-pi-{}", std::process::id()));
    std::fs::create_dir_all(&cwd).unwrap();
    let config = serde_json::json!({
        "extensions": [format!("{pi}/fixture-extension.ts")],
        "cwd": cwd,
    });
    let mut command = tokio::process::Command::new("node");
    command
        .arg(format!("{root}/adapters/rutis-style-host.mjs"))
        .arg(format!("{pi}/pi-extensions-adapter.ts"))
        .arg(config.to_string())
        .current_dir(&pi);
    let plugin = Plugin::spawn(command).await.expect("the pi adapter starts");
    assert!(plugin.hooks().contains(&"before_tool".to_string()));

    let requests = Requests::default();
    let provider = Recording {
        inner: MockProvider::new(vec![
            call("pi_echo", serde_json::json!({"text": "hi"})),
            call("pi_echo", serde_json::json!({"text": "a SECRET word"})),
            call("pi_fail", serde_json::json!({"why": "on purpose"})),
            call(
                "write_file",
                serde_json::json!({"path": ".env", "content": "KEY=1"}),
            ),
            call("pi_dynamic", serde_json::json!({})),
            text("done"),
        ]),
        requests: requests.clone(),
    };
    let mut agent = Agent::from_provider(provider, ModelConfig::mock())
        .with_tools(yoagent::tools::default_tools())
        .with_extension(plugin.required());
    let events = run(&mut agent, "go").await;
    let results = tool_results(&events);
    assert_eq!(results.len(), 5, "{results:?}");
    assert_eq!(results[0], ("pi echo: hi".to_string(), false));
    assert_eq!(
        results[1],
        ("pi echo: a [redacted] word".to_string(), false)
    );
    assert!(
        results[2].1 && results[2].0.contains("pi failure: on purpose"),
        "{results:?}"
    );
    assert!(
        results[3].1 && results[3].0.contains("is protected"),
        "{results:?}"
    );
    assert_eq!(results[4], ("dynamic ok".to_string(), false));
    assert!(!cwd.join(".env").exists(), "the protected file was written");
    assert_eq!(final_assistant(&events).0, StopReason::Stop);
    let _ = std::fs::remove_dir_all(&cwd);
}

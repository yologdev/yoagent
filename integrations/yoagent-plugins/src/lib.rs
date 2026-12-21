//! Run a yoagent [`Extension`] in another process, in any language.
//!
//! A plugin is a program that reads requests on stdin and writes replies on
//! stdout, one JSON object per line (see `PROTOCOL.md`). The loop asks it a
//! question at each hook it declared and waits for the answer, so a plugin
//! is called, not notified: it can do exactly what a Rust `Extension` can,
//! and nothing more.
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use yoagent::provider::ModelConfig;
//! use yoagent::Agent;
//! use yoagent_plugins::Plugin;
//!
//! let mut command = tokio::process::Command::new("node");
//! command.arg("policy.mjs");
//! let policy = Plugin::spawn(command).await?.required();
//! let agent = Agent::from_config(ModelConfig::mock()).with_extension(policy);
//! # let _ = agent; Ok(()) }
//! ```
//!
//! One plugin process is one extension: how several plugins combine, and
//! what a failure means, are the loop's own rules for extensions.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use yoagent::extension::{
    Extension, ExtensionError, ExtensionMode, InputContext, InputDecision, RunContext, RunEnd,
    RunHooks, RunOutcome, StopContext, StopDecision, ToolOutput, TurnDecision,
};
use yoagent::types::{
    AgentEvent, AgentTool, Content, Message, ToolCallRequest, ToolContext, ToolDecision, ToolError,
    ToolResult, TurnContext,
};

/// The protocol version this crate speaks. A plugin answering `initialize`
/// with another one is refused.
pub const PROTOCOL: u64 = 1;

/// A plugin that could not be started.
#[derive(Debug, Clone)]
pub struct PluginError(String);

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PluginError {}

/// Why a request got no usable answer.
#[derive(Debug, Clone)]
enum CallError {
    /// The process is gone.
    Closed(String),
    Timeout(Duration),
    Cancelled,
    /// The plugin answered with an error.
    Plugin(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed(why) => write!(f, "the plugin process ended ({why})"),
            Self::Timeout(limit) => write!(f, "no answer within {limit:?}"),
            Self::Cancelled => f.write_str("the run was cancelled"),
            Self::Plugin(message) => write!(f, "the plugin answered with an error: {message}"),
        }
    }
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, CallError>>>;

/// One plugin process: its stdin as a queue of lines, and the requests
/// waiting for a reply.
struct Connection {
    out: mpsc::UnboundedSender<String>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    /// Why the process is gone, once it is.
    closed: Mutex<Option<String>>,
    /// Killed when the last handle to the plugin is dropped.
    _child: tokio::sync::Mutex<tokio::process::Child>,
}

impl Connection {
    fn start(mut command: tokio::process::Command) -> Result<Arc<Self>, PluginError> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|e| PluginError(format!("the plugin could not be started: {e}")))?;
        let mut stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");

        let (out, mut lines) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                    || stdin.flush().await.is_err()
                {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(target: "yoagent_plugins::stderr", "{line}");
            }
        });

        let connection = Arc::new(Self {
            out,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: Mutex::new(None),
            _child: tokio::sync::Mutex::new(child),
        });
        tokio::spawn(Self::read(Arc::downgrade(&connection), stdout));
        Ok(connection)
    }

    /// Read replies until the plugin closes its output, then fail whatever
    /// still waits.
    async fn read(connection: Weak<Self>, stdout: tokio::process::ChildStdout) {
        let mut lines = BufReader::new(stdout).lines();
        let why = loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let Some(connection) = connection.upgrade() else {
                        return;
                    };
                    connection.receive(&line);
                }
                Ok(None) => break "it closed its output".to_string(),
                Err(e) => break format!("its output could not be read: {e}"),
            }
        };
        let Some(connection) = connection.upgrade() else {
            return;
        };
        *connection.closed.lock().unwrap() = Some(why.clone());
        let waiting: Vec<_> = connection.pending.lock().unwrap().drain().collect();
        for (_, reply) in waiting {
            let _ = reply.send(Err(CallError::Closed(why.clone())));
        }
    }

    fn receive(&self, line: &str) {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            tracing::warn!("a plugin wrote a line that is not JSON; skipped");
            return;
        };
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            let Some(reply) = self.pending.lock().unwrap().remove(&id) else {
                // Answered after its timeout or cancel: nobody waits.
                return;
            };
            let answer = match message.get("error") {
                Some(error) => Err(CallError::Plugin(
                    error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("(no message)")
                        .to_string(),
                )),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = reply.send(answer);
        } else if message.get("method").and_then(Value::as_str) == Some("log") {
            let text = message["params"]["message"].as_str().unwrap_or_default();
            match message["params"]["level"].as_str() {
                Some("error") => tracing::error!(target: "yoagent_plugins::plugin", "{text}"),
                Some("warn") => tracing::warn!(target: "yoagent_plugins::plugin", "{text}"),
                Some("debug") => tracing::debug!(target: "yoagent_plugins::plugin", "{text}"),
                _ => tracing::info!(target: "yoagent_plugins::plugin", "{text}"),
            }
        }
    }

    fn notify(&self, method: &str, params: Value) {
        let _ = self
            .out
            .send(json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string());
    }

    /// Ask and wait for the answer: at most `limit`, and no longer than the
    /// run lives. A request given up on is cancelled at the plugin.
    async fn request(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, CallError> {
        if let Some(why) = self.closed.lock().unwrap().clone() {
            return Err(CallError::Closed(why));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, reply);
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if self.out.send(line.to_string()).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(CallError::Closed("its input is closed".into()));
        }
        let cancelled = async {
            match cancel {
                Some(cancel) => cancel.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let gave_up = tokio::select! {
            answer = answer => {
                return answer.unwrap_or_else(|_| Err(CallError::Closed("it is gone".into())));
            }
            _ = tokio::time::sleep(limit) => CallError::Timeout(limit),
            _ = cancelled => CallError::Cancelled,
        };
        self.pending.lock().unwrap().remove(&id);
        self.notify("cancel", json!({"id": id}));
        Err(gave_up)
    }
}

/// A tool a plugin offers.
#[derive(Debug, Clone)]
struct ToolSpec {
    name: String,
    description: String,
    parameters: Value,
}

/// The tools in a plugin's answer (`initialize`, or `run/start` for tools
/// that depend on the run).
fn tool_specs(tools: &Value) -> Result<Vec<ToolSpec>, String> {
    let Some(tools) = tools.as_array() else {
        return Err("`tools` is not a list".into());
    };
    tools
        .iter()
        .map(|tool| {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .ok_or("a tool has no name")?;
            Ok(ToolSpec {
                name: name.to_string(),
                description: tool["description"].as_str().unwrap_or_default().to_string(),
                parameters: tool
                    .get("parameters")
                    .filter(|parameters| parameters.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            })
        })
        .collect()
}

/// What a plugin said about itself in `initialize`.
#[derive(Debug)]
struct Info {
    name: String,
    hooks: HashSet<String>,
    tools: Vec<ToolSpec>,
    filters_tool_output: bool,
    rechecks_modified_calls: bool,
    /// Whether `before_model` and `stop` carry the whole conversation.
    wants_messages: bool,
}

/// A plugin process, as an [`Extension`]. Cheap to clone; the process ends
/// when the last clone (and every run started from one) is dropped.
#[derive(Clone)]
pub struct Plugin {
    connection: Arc<Connection>,
    info: Arc<Info>,
    mode: ExtensionMode,
    hook_timeout: Duration,
    tool_timeout: Duration,
}

impl Plugin {
    /// Start `command` and ask it what it is. stdin and stdout are the
    /// protocol's; stderr goes to `debug!` (target `yoagent_plugins::stderr`).
    pub async fn spawn(command: tokio::process::Command) -> Result<Self, PluginError> {
        let connection = Connection::start(command)?;
        let hello = json!({
            "protocol": PROTOCOL,
            "host": {"name": "yoagent", "version": env!("CARGO_PKG_VERSION")},
        });
        let answer = connection
            .request("initialize", hello, Duration::from_secs(30), None)
            .await
            .map_err(|e| PluginError(format!("the plugin did not initialize: {e}")))?;
        let protocol = answer.get("protocol").and_then(Value::as_u64);
        if protocol != Some(PROTOCOL) {
            return Err(PluginError(format!(
                "the plugin speaks protocol {protocol:?}, this host {PROTOCOL}: upgrade the older side"
            )));
        }
        let name = answer
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| PluginError("the plugin gave no name".into()))?
            .to_string();
        let strings = |key: &str| -> HashSet<String> {
            answer
                .get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let tools = match answer.get("tools") {
            Some(tools) => {
                tool_specs(tools).map_err(|e| PluginError(format!("plugin {name}: {e}")))?
            }
            None => Vec::new(),
        };
        let flag = |key: &str| answer.get(key).and_then(Value::as_bool).unwrap_or(false);
        Ok(Self {
            info: Arc::new(Info {
                hooks: strings("hooks"),
                tools,
                filters_tool_output: flag("filters_tool_output"),
                rechecks_modified_calls: flag("rechecks_modified_calls"),
                wants_messages: flag("messages"),
                name,
            }),
            connection,
            mode: ExtensionMode::Advisory,
            hook_timeout: Duration::from_secs(30),
            tool_timeout: Duration::from_secs(300),
        })
    }

    /// A failure of this plugin fails the run (the default is advisory:
    /// logged, and the hook skipped).
    pub fn required(mut self) -> Self {
        self.mode = ExtensionMode::Required;
        self
    }

    /// How long a hook may take to answer (30 s by default).
    pub fn with_hook_timeout(mut self, limit: Duration) -> Self {
        self.hook_timeout = limit;
        self
    }

    /// How long one of the plugin's tools may run (300 s by default).
    pub fn with_tool_timeout(mut self, limit: Duration) -> Self {
        self.tool_timeout = limit;
        self
    }

    /// The names of the hooks the plugin declared.
    pub fn hooks(&self) -> Vec<String> {
        let mut hooks: Vec<String> = self.info.hooks.iter().cloned().collect();
        hooks.sort();
        hooks
    }

    /// Why the process is gone, if it is.
    pub fn exited(&self) -> Option<String> {
        self.connection.closed.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Extension for Plugin {
    fn name(&self) -> &str {
        &self.info.name
    }

    fn mode(&self) -> ExtensionMode {
        self.mode
    }

    fn filters_tool_output(&self) -> bool {
        self.info.filters_tool_output
    }

    fn rechecks_modified_calls(&self) -> bool {
        self.info.rechecks_modified_calls
    }

    async fn start_run(&self, run: &RunContext<'_>) -> Result<Box<dyn RunHooks>, ExtensionError> {
        let params = json!({
            "run_id": run.run_id,
            "label": run.label,
            "depth": run.depth,
            "parent_run_id": run.parent_run_id,
            "delegated_by": run.delegated_by,
            "inherited": run.inherited,
        });
        let started = self
            .connection
            .request("run/start", params, self.hook_timeout, Some(run.cancel))
            .await
            .map_err(|e| ExtensionError::new(format!("run/start: {e}")))?;
        // A plugin whose tools depend on the run lists them here; otherwise
        // the ones it declared in `initialize` stand.
        let tools = match started.get("tools") {
            Some(tools) => tool_specs(tools).map_err(ExtensionError::new)?,
            None => self.info.tools.clone(),
        };
        Ok(Box::new(PluginRun {
            tools,
            plugin: self.clone(),
            run_id: run.run_id.to_string(),
            cancel: run.cancel.clone(),
            failure: Mutex::new(None),
        }))
    }
}

/// One run's hooks: each is a request to the plugin, tagged with the run.
struct PluginRun {
    /// The tools offered to this run.
    tools: Vec<ToolSpec>,
    plugin: Plugin,
    run_id: String,
    cancel: CancellationToken,
    failure: Mutex<Option<String>>,
}

impl PluginRun {
    /// Ask the plugin's `hook`, if it declared it.
    async fn ask(&self, hook: &str, mut params: Value) -> Option<Result<Value, CallError>> {
        if !self.plugin.info.hooks.contains(hook) {
            return None;
        }
        params["run_id"] = json!(self.run_id);
        Some(
            self.plugin
                .connection
                .request(hook, params, self.plugin.hook_timeout, Some(&self.cancel))
                .await,
        )
    }

    /// Record a failure the hook's return type cannot carry: the loop takes
    /// it and applies the extension's mode.
    fn failed(&self, hook: &str, why: impl std::fmt::Display) -> String {
        let text = format!("{hook}: {why}");
        // A cancelled run is not the plugin's failure.
        if !self.cancel.is_cancelled() {
            self.failure.lock().unwrap().get_or_insert(text.clone());
        }
        text
    }

    fn messages(&self, messages: &impl serde::Serialize) -> Value {
        if self.plugin.info.wants_messages {
            serde_json::to_value(messages).unwrap_or(Value::Null)
        } else {
            Value::Null
        }
    }
}

fn text_of(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn call_json(call: &ToolCallRequest<'_>) -> Value {
    json!({"id": call.tool_call_id, "name": call.tool_name, "arguments": call.args})
}

#[async_trait::async_trait]
impl RunHooks for PluginRun {
    async fn tools(&mut self, _run: &RunContext<'_>) -> Vec<Arc<dyn AgentTool>> {
        self.tools
            .iter()
            .map(|spec| {
                Arc::new(PluginTool {
                    plugin: self.plugin.clone(),
                    run_id: self.run_id.clone(),
                    spec: spec.clone(),
                }) as Arc<dyn AgentTool>
            })
            .collect()
    }

    async fn on_input(&mut self, input: &InputContext<'_>) -> InputDecision {
        match self.ask("input", json!({"text": input.text})).await {
            None => InputDecision::Pass,
            Some(Ok(answer)) => match answer["decision"].as_str() {
                Some("pass") => InputDecision::Pass,
                Some("reject") => InputDecision::Reject(text_of(&answer, "reason")),
                other => InputDecision::Reject(
                    self.failed("input", format!("unknown decision {other:?}")),
                ),
            },
            // An input check that cannot answer does not let the input in.
            Some(Err(e)) => InputDecision::Reject(self.failed("input", e)),
        }
    }

    async fn before_model(&mut self, turn: &TurnContext<'_>) -> TurnDecision {
        let params = json!({
            "model": turn.model,
            "system_prompt": turn.system_prompt,
            "tools": turn.tools.iter().map(|tool| &tool.name).collect::<Vec<_>>(),
            "user_request": turn.user_request(),
            "messages": self.messages(&turn.messages),
        });
        match self.ask("before_model", params).await {
            None => TurnDecision::Continue,
            Some(Ok(answer)) => match answer["decision"].as_str() {
                Some("continue") => TurnDecision::Continue,
                Some("note") => TurnDecision::Note(text_of(&answer, "text")),
                Some("stop") => TurnDecision::Stop(text_of(&answer, "reason")),
                Some("fail") => TurnDecision::Fail(text_of(&answer, "reason")),
                other => TurnDecision::Fail(format!("before_model: unknown decision {other:?}")),
            },
            Some(Err(e)) => TurnDecision::Fail(format!("before_model: {e}")),
        }
    }

    async fn before_tool(&self, call: &ToolCallRequest<'_>) -> ToolDecision {
        let params = json!({
            "call": call_json(call),
            "user_request": call.user_request(),
            "latest_user_text": call.latest_user_text(),
        });
        let deny = |why: String| {
            ToolDecision::Deny(format!(
                "plugin {} could not judge this call ({why}), so it was not run",
                self.plugin.info.name
            ))
        };
        match self.ask("before_tool", params).await {
            None => ToolDecision::Allow,
            Some(Ok(answer)) => match (answer["decision"].as_str(), answer.get("arguments")) {
                (Some("allow"), _) => ToolDecision::Allow,
                (Some("modify"), Some(arguments)) => ToolDecision::Modify(arguments.clone()),
                (Some("deny"), _) => ToolDecision::Deny(text_of(&answer, "reason")),
                (other, _) => {
                    deny(self.failed("before_tool", format!("unusable answer {other:?}")))
                }
            },
            // A policy that cannot answer denies.
            Some(Err(e)) => deny(self.failed("before_tool", e)),
        }
    }

    async fn after_tool(
        &self,
        call: &ToolCallRequest<'_>,
        output: &mut ToolOutput,
    ) -> Result<(), ExtensionError> {
        let params = json!({
            "call": call_json(call),
            "output": {"content": output.result.content, "is_error": output.is_error},
        });
        let Some(answer) = self.ask("after_tool", params).await else {
            return Ok(());
        };
        let answer = answer.map_err(|e| ExtensionError::new(format!("after_tool: {e}")))?;
        if let Some(content) = answer.get("content") {
            output.result.content = serde_json::from_value::<Vec<Content>>(content.clone())
                .map_err(|e| ExtensionError::new(format!("after_tool: unusable content ({e})")))?;
        }
        Ok(())
    }

    async fn on_stop(&mut self, stop: &StopContext<'_>) -> StopDecision {
        let (answer_text, stop_reason) = match stop.answer {
            Message::Assistant {
                content,
                stop_reason,
                ..
            } => (
                content
                    .iter()
                    .filter_map(|block| match block {
                        Content::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                serde_json::to_value(stop_reason).unwrap_or(Value::Null),
            ),
            _ => (String::new(), Value::Null),
        };
        let params = json!({
            "answer": answer_text,
            "stop_reason": stop_reason,
            "continues": stop.continues,
            "messages": self.messages(&stop.messages),
        });
        match self.ask("stop", params).await {
            None => StopDecision::Accept,
            Some(Ok(answer)) => match answer["decision"].as_str() {
                Some("accept") => StopDecision::Accept,
                Some("continue") => StopDecision::Continue(text_of(&answer, "text")),
                Some("fail") => StopDecision::Fail(text_of(&answer, "reason")),
                other => {
                    self.failed("stop", format!("unknown decision {other:?}"));
                    StopDecision::Accept
                }
            },
            Some(Err(e)) => {
                self.failed("stop", e);
                StopDecision::Accept
            }
        }
    }

    fn on_event(&self, event: &AgentEvent) {
        if self.plugin.info.hooks.contains("event") {
            if let Ok(event) = serde_json::to_value(event) {
                self.plugin
                    .connection
                    .notify("event", json!({"run_id": self.run_id, "event": event}));
            }
        }
    }

    fn take_failure(&self) -> Option<String> {
        self.failure.lock().unwrap().take()
    }

    async fn finish(&mut self, outcome: &RunOutcome) {
        let (end, reason) = match outcome.end() {
            RunEnd::Completed => ("completed", None),
            RunEnd::Stopped { reason } => ("stopped", Some(reason.clone())),
            RunEnd::Rejected { reason } => ("rejected", Some(reason.clone())),
            RunEnd::Cancelled => ("cancelled", None),
            RunEnd::Failed { error, .. } => ("failed", Some(error.clone())),
            _ => ("ended", None),
        };
        let params = json!({"run_id": self.run_id, "outcome": end, "reason": reason});
        // The run is over: its cancel token no longer bounds this.
        let _ = self
            .plugin
            .connection
            .request("run/end", params, Duration::from_secs(4), None)
            .await;
    }
}

/// A tool the plugin offers, for one run.
struct PluginTool {
    plugin: Plugin,
    run_id: String,
    spec: ToolSpec,
}

#[async_trait::async_trait]
impl AgentTool for PluginTool {
    fn name(&self) -> &str {
        &self.spec.name
    }

    fn label(&self) -> &str {
        &self.spec.name
    }

    fn description(&self) -> &str {
        &self.spec.description
    }

    fn parameters_schema(&self) -> Value {
        self.spec.parameters.clone()
    }

    async fn execute(&self, params: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let request = json!({
            "run_id": self.run_id,
            "call": {"id": ctx.tool_call_id, "name": self.spec.name, "arguments": params},
        });
        let answer = self
            .plugin
            .connection
            .request(
                "tool/call",
                request,
                self.plugin.tool_timeout,
                Some(&ctx.cancel),
            )
            .await
            .map_err(|e| match e {
                CallError::Cancelled => ToolError::Cancelled,
                other => ToolError::Failed(format!("plugin {}: {other}", self.plugin.info.name)),
            })?;
        let content: Vec<Content> = match answer.get("content") {
            Some(content) => serde_json::from_value(content.clone())
                .map_err(|e| ToolError::Failed(format!("unusable tool result ({e})")))?,
            None => Vec::new(),
        };
        if answer
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let text: Vec<&str> = content
                .iter()
                .filter_map(|block| match block {
                    Content::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            return Err(ToolError::Failed(text.join("\n")));
        }
        Ok(ToolResult {
            content,
            details: answer.get("details").cloned().unwrap_or(Value::Null),
        })
    }
}

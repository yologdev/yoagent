//! The plugin client: one plugin, on any carrier, as one [`Extension`].

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use yoagent::extension::{
    Extension, ExtensionError, ExtensionMode, InputContext, InputDecision, RunContext, RunEnd,
    RunHooks, RunOutcome, StopContext, StopDecision, ToolOutput, TurnDecision,
};
use yoagent::types::{
    AgentEvent, AgentTool, Content, Message, ToolCallRequest, ToolContext, ToolDecision, ToolError,
    ToolResult, TurnContext, UserRequestParts, UserRequestSource,
};

use crate::carrier::{Carrier, CarrierError, FromPlugin};
use yoagent::rt::{MaybeSend, MaybeSync};

/// Something the host does for a plugin that asks: put a question to the
/// person, get an approval, say where the workspace is. Granted to a plugin
/// by name with [`PluginOptions::host_function`]; the plugin calls it while
/// it answers a hook or runs a tool.
///
/// What functions exist, and what their arguments mean, is the host's own:
/// the protocol defines none.
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait HostFunction: MaybeSend + MaybeSync {
    /// Do it. The result is a JSON object; an error's text goes back to the
    /// plugin.
    ///
    /// On the child-process carrier the future is dropped when the request
    /// the plugin was answering ends first (its time ran out, the run was
    /// cancelled), or when the plugin is closed or dropped; a plugin has at
    /// most 64 calls open. Other carriers may let a call run to its end.
    async fn call(&self, call: HostCall<'_>) -> Result<Value, HostError>;
}

/// One call of a [`HostFunction`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HostCall<'a> {
    /// The function's name, as granted.
    pub name: &'a str,
    /// Its arguments, as the plugin sent them (a JSON object, or `null`).
    pub arguments: &'a Value,
    /// The plugin that called, by the name it gave itself in `initialize`:
    /// good for a message. It is the plugin's own word, and two plugins
    /// may give the same one. What cannot be forged is which plugin a
    /// function was granted to: a host that must know who calls grants
    /// each plugin its own function value.
    pub plugin: &'a str,
    /// The run the plugin says the call is for.
    pub run_id: Option<&'a str>,
    /// What inside the plugin called (a package, a file), as the plugin
    /// says: good for a message, not for deciding what is allowed.
    pub source: Option<&'a str>,
}

/// Why a [`HostFunction`] did not do what was asked. Its text is what the
/// plugin gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError(pub String);

impl HostError {
    /// An error saying `why`.
    pub fn new(why: impl Into<String>) -> Self {
        Self(why.into())
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HostError {}

/// The protocol version this crate speaks. A plugin that answers
/// `initialize` with another one is refused.
pub const PROTOCOL: u64 = 1;

/// The `tracing` target of a plugin's own log lines (its `log`
/// notifications). Each event carries the fields `plugin`, `run_id` and
/// `source` (empty when the plugin gave none).
pub const PLUGIN_LOG_TARGET: &str = "yoagent_plugins::plugin";

/// How long a plugin may take to answer `run/end`. Shorter than the loop's
/// own limit for an extension's `finish`, so the plugin's is the one that
/// ends the wait.
const RUN_END_LIMIT: Duration = Duration::from_secs(4);

/// A hook a plugin may declare in `initialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Hook {
    /// `run/start` and `run/end`.
    Run,
    /// `input`.
    Input,
    /// `before_model`.
    BeforeModel,
    /// `before_tool`.
    BeforeTool,
    /// `after_tool`.
    AfterTool,
    /// `stop`.
    Stop,
    /// `event` notifications.
    Event,
}

impl Hook {
    const ALL: [Hook; 7] = [
        Hook::Run,
        Hook::Input,
        Hook::BeforeModel,
        Hook::BeforeTool,
        Hook::AfterTool,
        Hook::Stop,
        Hook::Event,
    ];

    /// The name the protocol gives it.
    pub fn name(self) -> &'static str {
        match self {
            Hook::Run => "run",
            Hook::Input => "input",
            Hook::BeforeModel => "before_model",
            Hook::BeforeTool => "before_tool",
            Hook::AfterTool => "after_tool",
            Hook::Stop => "stop",
            Hook::Event => "event",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|hook| hook.name() == name)
    }
}

/// A plugin that could not be taken into use.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginError {
    /// It could not be started: its process, or whatever else carries it.
    Spawn(String),
    /// It gave no answer to `initialize`: it is gone, or took too long.
    NoAnswer(String),
    /// It answered `initialize` with an error: it refuses this host.
    Refused(String),
    /// It speaks another protocol version (`None`: it named none, or not as
    /// a whole number).
    Protocol {
        /// The version the plugin answered with.
        plugin: Option<u64>,
    },
    /// Its answer to `initialize` cannot be used. Says what is wrong.
    Invalid(String),
    /// It cannot be put where the host tried to put it (a
    /// [`PluginSlot`](crate::PluginSlot), a [`PluginTools`](crate::PluginTools)
    /// name). Says why.
    Unfit(String),
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(why) => write!(f, "the plugin could not be started: {why}"),
            Self::NoAnswer(why) => write!(f, "the plugin did not initialize: {why}"),
            Self::Refused(why) => write!(f, "the plugin refused to start: {why}"),
            Self::Protocol { plugin: Some(v) } => write!(
                f,
                "the plugin speaks protocol {v}, this host {PROTOCOL}: upgrade the older side"
            ),
            Self::Protocol { plugin: None } => {
                write!(f, "the plugin named no protocol version (a whole number)")
            }
            Self::Invalid(why) => write!(f, "the plugin's `initialize` answer is unusable: {why}"),
            Self::Unfit(why) => write!(f, "the plugin cannot be used here: {why}"),
        }
    }
}

impl std::error::Error for PluginError {}

/// Why one request got no usable answer.
#[derive(Debug, Clone)]
enum CallError {
    Carrier(CarrierError),
    Timeout(Duration),
    Cancelled,
    /// A reply that is not what the method may answer.
    Invalid(String),
    /// The run's `run/start` failed, so the plugin is not asked in it.
    NotStarted(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Carrier(e) => e.fmt(f),
            Self::Timeout(limit) => write!(f, "no answer within {limit:?}"),
            Self::Cancelled => f.write_str("the run was cancelled"),
            Self::Invalid(why) => write!(f, "an unusable answer ({why})"),
            Self::NotStarted(why) => write!(f, "it could not start this run ({why})"),
        }
    }
}

/// How long a plugin's answers to one kind of request took, as the host
/// saw it: from sending the request to having its answer or giving up, the
/// way to the plugin and back included. Cumulative since the plugin was
/// connected, or since the last [`Plugin::take_timings`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HookTiming {
    /// The protocol's name for the request: `initialize`, `run/start`,
    /// `run/end`, `input`, `before_model`, `before_tool`, `after_tool`,
    /// `stop`, or `tool/call`.
    pub request: &'static str,
    /// The tool, when `request` is `tool/call`.
    pub tool: Option<String>,
    /// Requests made.
    pub calls: u64,
    /// Requests that got no answer to read: an error reply, a time limit,
    /// a plugin that was gone, a result that is not an object. An answer
    /// the host then refuses for what it says (no decision, a tool result
    /// without content) is not counted here, nor is a tool's own error
    /// result.
    pub failed: u64,
    /// Requests the host gave up on before they were answered, because
    /// their run was cancelled.
    /// Their time up to then is in `total` and `max`.
    pub cancelled: u64,
    /// The time of all of them together.
    pub total: Duration,
    /// The longest single one.
    pub max: Duration,
}

/// The timings of one plugin, shared by its clones.
#[derive(Default)]
struct Timings(Mutex<Vec<HookTiming>>);

impl Timings {
    fn record(
        &self,
        request: &'static str,
        tool: Option<&str>,
        took: Duration,
        how: &Result<Value, CallError>,
    ) {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let at = all
            .iter()
            .position(|t| t.request == request && t.tool.as_deref() == tool);
        let at = at.unwrap_or_else(|| {
            all.push(HookTiming {
                request,
                tool: tool.map(str::to_string),
                calls: 0,
                failed: 0,
                cancelled: 0,
                total: Duration::ZERO,
                max: Duration::ZERO,
            });
            all.len() - 1
        });
        let timing = &mut all[at];
        timing.calls += 1;
        match how {
            Ok(_) => {}
            Err(CallError::Cancelled) => timing.cancelled += 1,
            Err(_) => timing.failed += 1,
        }
        timing.total += took;
        timing.max = timing.max.max(took);
    }

    fn list(&self, reset: bool) -> Vec<HookTiming> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if reset {
            std::mem::take(&mut *all)
        } else {
            all.clone()
        }
    }
}

/// Ask and wait: at most `limit`, and no longer than `cancel` allows. Giving
/// up drops the carrier's future, which is how the carrier learns of it.
/// The time it took goes into `timings`.
async fn ask(
    timings: &Timings,
    carrier: &dyn Carrier,
    method: &'static str,
    params: Value,
    limit: Option<Duration>,
    cancel: Option<&CancellationToken>,
) -> Result<Value, CallError> {
    let tool = match method {
        "tool/call" => params["call"]["name"].as_str().map(str::to_string),
        _ => None,
    };
    // Recorded when dropped too: the loop gives up on a hook by dropping
    // this future when its run is cancelled, and that request counts.
    struct Timed<'a> {
        timings: &'a Timings,
        method: &'static str,
        tool: Option<String>,
        started: yoagent::rt::Instant,
        recorded: bool,
    }
    impl Timed<'_> {
        fn record(&mut self, how: &Result<Value, CallError>) {
            self.recorded = true;
            let took = self.started.elapsed();
            self.timings
                .record(self.method, self.tool.as_deref(), took, how);
        }
    }
    impl Drop for Timed<'_> {
        fn drop(&mut self) {
            if !self.recorded {
                self.record(&Err(CallError::Cancelled));
            }
        }
    }
    let mut timed = Timed {
        timings,
        method,
        tool,
        started: yoagent::rt::Instant::now(),
        recorded: false,
    };
    let answer = ask_untimed(carrier, method, params, limit, cancel).await;
    timed.record(&answer);
    answer
}

async fn ask_untimed(
    carrier: &dyn Carrier,
    method: &str,
    params: Value,
    limit: Option<Duration>,
    cancel: Option<&CancellationToken>,
) -> Result<Value, CallError> {
    let cancelled = async {
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let timed_out = async {
        match limit {
            Some(limit) => {
                yoagent::rt::sleep(limit).await;
                limit
            }
            None => std::future::pending().await,
        }
    };
    let answer = tokio::select! {
        biased;
        _ = cancelled => return Err(CallError::Cancelled),
        answer = carrier.request(method, params) => answer.map_err(CallError::Carrier)?,
        limit = timed_out => return Err(CallError::Timeout(limit)),
    };
    if answer.is_object() {
        Ok(answer)
    } else {
        Err(CallError::Invalid("the result is not an object".into()))
    }
}

/// A tool a plugin offers.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ToolInfo {
    /// The tool's name.
    pub name: String,
    /// Its description for the model.
    pub description: String,
    /// The JSON Schema of its parameters.
    pub parameters: Value,
    /// What inside the plugin offers it (a package, a file), when the
    /// plugin said.
    pub source: Option<String>,
}

fn tool_infos(tools: &Value) -> Result<Vec<ToolInfo>, String> {
    let Some(tools) = tools.as_array() else {
        return Err("`tools` is not a list".into());
    };
    let mut seen = HashSet::new();
    tools
        .iter()
        .map(|tool| {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or("a tool has no name")?;
            if !seen.insert(name) {
                return Err(format!("two tools are named `{name}`"));
            }
            Ok(ToolInfo {
                name: name.to_string(),
                description: text_of(tool, "description"),
                parameters: tool
                    .get("parameters")
                    .filter(|parameters| parameters.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                source: tool
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
        })
        .collect()
}

/// What a plugin said about itself in `initialize`.
#[derive(Debug, Clone)]
pub struct PluginInfo {
    name: String,
    version: Option<String>,
    hooks: Vec<Hook>,
    tools: Vec<ToolInfo>,
    filters_tool_output: bool,
    rechecks_modified_calls: bool,
    wants_messages: bool,
    /// The event types it wants; `None`: all.
    events: Option<HashSet<String>>,
}

impl PluginInfo {
    /// The plugin's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The plugin's own version, when it gave one.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// The hooks the host will send it, in the protocol's order. Empty for
    /// a plugin used for its tools only.
    pub fn hooks(&self) -> &[Hook] {
        &self.hooks
    }

    /// Whether the host will send it `hook`.
    pub fn has(&self, hook: Hook) -> bool {
        self.hooks.contains(&hook)
    }

    /// The tools it offers to every run. A plugin with the
    /// [`Run`](Hook::Run) hook may offer other ones to a given run.
    pub fn tools(&self) -> &[ToolInfo] {
        &self.tools
    }

    /// Whether its `after_tool` filters tool output.
    pub fn filters_tool_output(&self) -> bool {
        self.filters_tool_output
    }

    /// Whether its `before_tool` is asked again about a rewritten call.
    pub fn rechecks_modified_calls(&self) -> bool {
        self.rechecks_modified_calls
    }

    fn parse(answer: &Value, tools_only: bool) -> Result<Self, PluginError> {
        match answer.get("protocol").and_then(Value::as_u64) {
            Some(PROTOCOL) => {}
            other => return Err(PluginError::Protocol { plugin: other }),
        }
        let name = answer
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| PluginError::Invalid("it has no name".into()))?
            .to_string();
        // `None`: the member is missing. A list with anything but strings
        // in it is refused rather than read as a shorter list.
        let strings = |key: &str| -> Result<Option<Vec<&str>>, PluginError> {
            let Some(value) = answer.get(key).filter(|value| !value.is_null()) else {
                return Ok(None);
            };
            value
                .as_array()
                .and_then(|items| items.iter().map(Value::as_str).collect())
                .map(Some)
                .ok_or_else(|| PluginError::Invalid(format!("`{key}` is not a list of strings")))
        };
        let flag = |key: &str| -> Result<bool, PluginError> {
            match answer.get(key).filter(|value| !value.is_null()) {
                None => Ok(false),
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| PluginError::Invalid(format!("`{key}` is not a boolean"))),
            }
        };
        // Required: a plugin that names no hooks by mistake would be
        // installed judging nothing.
        let declared =
            strings("hooks")?.ok_or_else(|| PluginError::Invalid("it has no `hooks`".into()))?;
        let hooks = if tools_only {
            Vec::new()
        } else {
            // In the protocol's order, each once, unknown names left out.
            Hook::ALL
                .into_iter()
                .filter(|hook| declared.contains(&hook.name()))
                .collect()
        };
        // Ignored, as the protocol says (a newer plugin may name more), but
        // said aloud: a misspelt hook is a policy that judges nothing.
        for unknown in declared.iter().filter(|n| Hook::from_name(n).is_none()) {
            tracing::warn!(plugin = %name, hook = %unknown, "a hook this host does not know; ignored");
        }
        let tools = match answer.get("tools").filter(|tools| !tools.is_null()) {
            Some(tools) => tool_infos(tools).map_err(PluginError::Invalid)?,
            None => Vec::new(),
        };
        let (filters, rechecks, wants_messages) = (
            flag("filters_tool_output")?,
            flag("rechecks_modified_calls")?,
            flag("messages")?,
        );
        // A flag is about a hook: without it the host would treat the plugin
        // as a filter (or recheck) that is never asked.
        for (set, flag, hook) in [
            (filters, "filters_tool_output", "after_tool"),
            (rechecks, "rechecks_modified_calls", "before_tool"),
        ] {
            if set && !declared.contains(&hook) {
                return Err(PluginError::Invalid(format!(
                    "`{flag}` without the `{hook}` hook"
                )));
            }
        }
        Ok(Self {
            version: answer
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_string),
            hooks,
            tools,
            filters_tool_output: !tools_only && filters,
            rechecks_modified_calls: !tools_only && rechecks,
            wants_messages,
            events: strings("events")?.map(|types| types.into_iter().map(str::to_string).collect()),
            name,
        })
    }
}

/// How a plugin is taken into use. See [`Plugin::connect_with`].
#[derive(Clone)]
pub struct PluginOptions {
    tools_only: bool,
    initialize_timeout: Duration,
    pub(crate) own_process_group: bool,
    host_functions: HashMap<String, Arc<dyn HostFunction>>,
}

impl std::fmt::Debug for PluginOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut functions: Vec<&String> = self.host_functions.keys().collect();
        functions.sort();
        f.debug_struct("PluginOptions")
            .field("tools_only", &self.tools_only)
            .field("initialize_timeout", &self.initialize_timeout)
            .field("own_process_group", &self.own_process_group)
            .field("host_functions", &functions)
            .finish()
    }
}

impl Default for PluginOptions {
    fn default() -> Self {
        Self {
            tools_only: false,
            initialize_timeout: Duration::from_secs(30),
            own_process_group: false,
            host_functions: HashMap::new(),
        }
    }
}

impl PluginOptions {
    /// The defaults: every hook the plugin declares, 30 s for `initialize`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Use the plugin's tools and none of its hooks, whatever it declares.
    /// The plugin is told, and may refuse to start. For a package the host
    /// trusts to offer tools but not to judge or change the run.
    pub fn tools_only(mut self) -> Self {
        self.tools_only = true;
        self
    }

    /// Let the plugin call `function` under `name`. A plugin may call only
    /// what it was granted here, and is told the names when it starts; a
    /// plugin granted nothing can call nothing. Granting the same name
    /// again replaces the function.
    pub fn host_function(
        mut self,
        name: impl Into<String>,
        function: impl HostFunction + 'static,
    ) -> Self {
        // Not `Send` on wasm32, where nothing is.
        #[allow(clippy::arc_with_non_send_sync)]
        let function: Arc<dyn HostFunction> = Arc::new(function);
        self.host_functions.insert(name.into(), function);
        self
    }

    /// Start a plugin process ([`Plugin::spawn_with`]) as the leader of a
    /// process group of its own, and kill the whole group when the plugin
    /// is closed or dropped. For a command that starts others: a launcher
    /// (`npx`, a shell script) whose real plugin would otherwise live on.
    /// Unix only; ignored elsewhere and by other carriers.
    ///
    /// Off by default: the plugin stays in the host's group (a terminal's
    /// Ctrl+C reaches it), and only the command itself is killed.
    pub fn own_process_group(mut self, yes: bool) -> Self {
        self.own_process_group = yes;
        self
    }

    /// How long `initialize` may take (30 s by default).
    pub fn with_initialize_timeout(mut self, limit: Duration) -> Self {
        self.initialize_timeout = limit;
        self
    }
}

/// How long each kind of request may take.
#[derive(Debug, Clone)]
struct Limits {
    hook: Option<Duration>,
    per_hook: HashMap<Hook, Option<Duration>>,
    tool: Option<Duration>,
}

impl Limits {
    fn of(&self, hook: Hook) -> Option<Duration> {
        self.per_hook.get(&hook).copied().unwrap_or(self.hook)
    }
}

/// Receives what the plugin sends on its own: its log lines, and its calls
/// of the host functions it was granted.
#[derive(Default)]
struct Inbox {
    /// Set once `initialize` named the plugin.
    name: OnceLock<String>,
    functions: HashMap<String, Arc<dyn HostFunction>>,
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl FromPlugin for Inbox {
    async fn request(&self, method: &str, params: Value) -> Result<Value, CarrierError> {
        let refuse = |code: i64, message: String| Err(CarrierError::Plugin { code, message });
        if method != "host/call" {
            return refuse(-32601, format!("unknown method {method}"));
        }
        // Not while it is still starting: it has not said what it is.
        let Some(plugin) = self.name.get() else {
            return refuse(
                -32600,
                "no host call before `initialize` is answered".into(),
            );
        };
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let Some(function) = self.functions.get(name) else {
            // Unknown and not granted read the same: a plugin learns
            // nothing about what the host has for others.
            return refuse(
                -32602,
                format!("no host function named `{name}` for this plugin"),
            );
        };
        let text = |key: &str| params.get(key).and_then(Value::as_str);
        let call = HostCall {
            name,
            arguments: params.get("arguments").unwrap_or(&Value::Null),
            plugin,
            run_id: text("run_id"),
            source: text("source"),
        };
        match function.call(call).await {
            Ok(result) if result.is_object() => Ok(result),
            Ok(_) => {
                tracing::error!(
                    function = name,
                    "a host function's result is not an object; the plugin gets an error"
                );
                refuse(
                    -32603,
                    format!("the host function `{name}` answered no object"),
                )
            }
            Err(e) => refuse(-32000, e.to_string()),
        }
    }

    fn notification(&self, method: &str, params: &Value) {
        if method != "log" {
            tracing::debug!(method, "a notification this host does not know; ignored");
            return;
        }
        let plugin = self.name.get().map(String::as_str).unwrap_or("");
        let field = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or("");
        let (message, run_id, source) = (field("message"), field("run_id"), field("source"));
        match field("level") {
            "error" => {
                tracing::error!(target: PLUGIN_LOG_TARGET, plugin, run_id, source, "{message}")
            }
            "warn" => {
                tracing::warn!(target: PLUGIN_LOG_TARGET, plugin, run_id, source, "{message}")
            }
            "debug" => {
                tracing::debug!(target: PLUGIN_LOG_TARGET, plugin, run_id, source, "{message}")
            }
            _ => tracing::info!(target: PLUGIN_LOG_TARGET, plugin, run_id, source, "{message}"),
        }
    }
}

/// A plugin, as an [`Extension`]. Cheap to clone; the plugin is closed when
/// the last clone, and every run started from one, is dropped.
///
/// One plugin is one extension: how several plugins combine, and what a
/// failure means, are the loop's own rules for extensions. A plugin is
/// advisory unless made [`required`](Self::required).
#[derive(Clone)]
pub struct Plugin {
    carrier: Arc<dyn Carrier>,
    info: Arc<PluginInfo>,
    mode: ExtensionMode,
    limits: Limits,
    timings: Arc<Timings>,
}

impl Plugin {
    /// Take the plugin behind `carrier` into use: send `initialize` and
    /// read what it is.
    pub async fn connect(carrier: Arc<dyn Carrier>) -> Result<Self, PluginError> {
        Self::connect_with(carrier, PluginOptions::new()).await
    }

    /// [`connect`](Self::connect), with options.
    pub async fn connect_with(
        carrier: Arc<dyn Carrier>,
        options: PluginOptions,
    ) -> Result<Self, PluginError> {
        let mut granted: Vec<&String> = options.host_functions.keys().collect();
        granted.sort();
        let mut hello = json!({
            "protocol": PROTOCOL,
            "host": {"name": "yoagent-plugins", "version": env!("CARGO_PKG_VERSION")},
        });
        if !granted.is_empty() {
            hello["host_functions"] = json!(granted);
        }
        // Not `Send` on wasm32, where nothing is.
        #[allow(clippy::arc_with_non_send_sync)]
        let inbox = Arc::new(Inbox {
            name: OnceLock::new(),
            functions: options.host_functions.clone(),
        });
        carrier.attach(inbox.clone());
        if options.tools_only {
            hello["tools_only"] = json!(true);
        }
        let limit = Some(options.initialize_timeout);
        let timings = Arc::new(Timings::default());
        let answer = match ask(&timings, &*carrier, "initialize", hello, limit, None).await {
            Ok(answer) => answer,
            Err(CallError::Carrier(CarrierError::Plugin { message, .. })) => {
                return Err(PluginError::Refused(message))
            }
            Err(CallError::Invalid(why)) => return Err(PluginError::Invalid(why)),
            Err(e) => return Err(PluginError::NoAnswer(e.to_string())),
        };
        let info = PluginInfo::parse(&answer, options.tools_only)?;
        let _ = inbox.name.set(info.name.clone());
        if info.has(Hook::Event) && !carrier.carries_notifications() {
            tracing::warn!(plugin = %info.name, "the plugin asked for events, which this carrier does not carry; it gets none");
        }
        Ok(Self {
            carrier,
            info: Arc::new(info),
            mode: ExtensionMode::Advisory,
            limits: Limits {
                hook: Some(Duration::from_secs(30)),
                per_hook: HashMap::new(),
                tool: Some(Duration::from_secs(300)),
            },
            timings,
        })
    }

    /// A failure of this plugin fails the run. The default is advisory: the
    /// failure is logged and the run goes on (a policy that cannot answer
    /// still denies the call it was asked about).
    pub fn required(mut self) -> Self {
        self.mode = ExtensionMode::Required;
        self
    }

    /// How long a hook may take to answer (30 s by default), for every hook
    /// without a limit of its own.
    pub fn with_hook_timeout(mut self, limit: Duration) -> Self {
        self.limits.hook = Some(limit);
        self
    }

    /// How long `hook` may take: `None` waits as long as the run lives, for
    /// a hook a person answers. `run/end` keeps its own short limit.
    pub fn with_timeout_for(mut self, hook: Hook, limit: Option<Duration>) -> Self {
        self.limits.per_hook.insert(hook, limit);
        self
    }

    /// How long one of the plugin's tools may run (300 s by default);
    /// `None` waits as long as the run lives.
    pub fn with_tool_timeout(mut self, limit: Option<Duration>) -> Self {
        self.limits.tool = limit;
        self
    }

    /// What the plugin said about itself: its name, hooks and tools.
    pub fn info(&self) -> &PluginInfo {
        &self.info
    }

    /// How long this plugin's answers took, per kind of request and per
    /// tool, since it was connected or since the last
    /// [`take_timings`](Self::take_timings). Kept always: two clock reads
    /// and a short lock per request.
    pub fn timings(&self) -> Vec<HookTiming> {
        self.timings.list(false)
    }

    /// [`timings`](Self::timings), and start counting from zero: called at
    /// a run's end, the figures of that run alone (with one run at a time).
    pub fn take_timings(&self) -> Vec<HookTiming> {
        self.timings.list(true)
    }

    /// Why the plugin is gone, if it is: for a process, how it exited and
    /// the last it wrote to its standard error.
    pub fn exited(&self) -> Option<String> {
        self.carrier.closed()
    }

    /// End the plugin now, for every clone of it. A plugin process is told
    /// to exit (its input is closed), given `grace` to do so, and then
    /// killed. Runs still using the plugin find it gone: its checks refuse.
    ///
    /// Without this, a plugin process is killed at once when the last clone
    /// is dropped, with no time to finish anything.
    pub async fn close(&self, grace: Duration) {
        self.carrier.close(grace).await;
    }
}

impl Plugin {
    /// `run/start` failed. An error here makes the loop fail the run for a
    /// required or filtering plugin, which is right, but leave any other
    /// one out of the run: its checks would then pass everything. So a
    /// plugin with a check stays in the run, and each check fails closed.
    fn not_started(
        &self,
        run: &RunContext<'_>,
        why: String,
    ) -> Result<Box<dyn RunHooks>, ExtensionError> {
        let checks = [Hook::Input, Hook::BeforeTool, Hook::AfterTool]
            .into_iter()
            .any(|hook| self.info.has(hook));
        let fails_the_run = self.mode == ExtensionMode::Required || self.info.filters_tool_output;
        if fails_the_run || !checks || run.cancel.is_cancelled() {
            return Err(ExtensionError::new(format!("run/start: {why}")));
        }
        tracing::warn!(run_id = %run.run_id, plugin = %self.info.name, "run/start failed; the plugin's checks refuse for this run: {why}");
        Ok(Box::new(PluginRun {
            tools: Vec::new(),
            plugin: self.clone(),
            run_id: run.run_id.to_string(),
            cancel: run.cancel.clone(),
            failure: Mutex::new(None),
            not_started: Some(why),
        }))
    }
}

impl std::fmt::Debug for Plugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plugin")
            .field("info", &self.info)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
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
        let mut tools = self.info.tools.clone();
        if self.info.has(Hook::Run) {
            let params = json!({
                "run_id": run.run_id,
                "label": run.label,
                "depth": run.depth,
                "parent_run_id": run.parent_run_id,
                "delegated_by": run.delegated_by,
                "inherited": run.inherited,
            });
            let limit = self.limits.of(Hook::Run);
            let started = ask(
                &self.timings,
                &*self.carrier,
                "run/start",
                params,
                limit,
                Some(run.cancel),
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(|started| {
                // A plugin whose tools depend on the run lists them here.
                match started.get("tools").filter(|tools| !tools.is_null()) {
                    Some(listed) => tool_infos(listed).map(Some),
                    None => Ok(None),
                }
            });
            match started {
                Ok(Some(listed)) => tools = listed,
                Ok(None) => {}
                Err(why) => return self.not_started(run, why),
            }
        }
        Ok(Box::new(PluginRun {
            tools,
            plugin: self.clone(),
            run_id: run.run_id.to_string(),
            cancel: run.cancel.clone(),
            failure: Mutex::new(None),
            not_started: None,
        }))
    }
}

/// One run's hooks: each is a request to the plugin, tagged with the run.
struct PluginRun {
    /// The tools offered to this run.
    tools: Vec<ToolInfo>,
    plugin: Plugin,
    run_id: String,
    cancel: CancellationToken,
    failure: Mutex<Option<String>>,
    /// Why `run/start` failed, for a run the plugin stays in only to
    /// refuse: its checks fail closed and nothing else is sent.
    not_started: Option<String>,
}

impl PluginRun {
    /// Ask the plugin's `hook`; `None` when it did not declare it.
    async fn ask(&self, hook: Hook, mut params: Value) -> Option<Result<Value, CallError>> {
        if !self.plugin.info.has(hook) {
            return None;
        }
        if let Some(why) = &self.not_started {
            return Some(Err(CallError::NotStarted(why.clone())));
        }
        params["run_id"] = json!(self.run_id);
        let limit = self.plugin.limits.of(hook);
        Some(
            ask(
                &self.plugin.timings,
                &*self.plugin.carrier,
                hook.name(),
                params,
                limit,
                Some(&self.cancel),
            )
            .await,
        )
    }

    /// Record a failure the hook's return type cannot carry: the loop takes
    /// it and applies the extension's mode.
    fn failed(&self, hook: Hook, why: impl std::fmt::Display) -> String {
        let text = format!("{}: {why}", hook.name());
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

/// The text a decision is for (`note`, `continue`): without it the decision
/// is not one.
fn needed_text(answer: &Value) -> Option<String> {
    answer
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Why a plugin refused. The refusal stands without one.
fn reason_of(answer: &Value) -> String {
    match answer.get("reason").and_then(Value::as_str) {
        Some(reason) if !reason.is_empty() => reason.to_string(),
        _ => "(the plugin gave no reason)".to_string(),
    }
}

fn call_json(call: &ToolCallRequest<'_>) -> Value {
    json!({"id": call.tool_call_id, "name": call.tool_name, "arguments": call.args})
}

/// The protocol's "user request": the parts, and the same as one string.
fn user_request_json(parts: Option<UserRequestParts>, text: Option<String>) -> Value {
    let Some(parts) = parts else {
        return Value::Null;
    };
    let source = match parts.source {
        UserRequestSource::Conversation => "conversation",
        UserRequestSource::RunPrompts => "run_prompts",
        _ => "unknown",
    };
    let reply = parts
        .reply
        .as_ref()
        .map(|reply| json!({"question": reply.question, "earlier_request": reply.earlier_request}));
    json!({
        "text": text.unwrap_or_else(|| parts.latest.clone()),
        "latest": parts.latest,
        "reply": reply,
        "source": source,
        "run_prompts": parts.run_prompts,
    })
}

/// Content a plugin sent: text and image blocks only.
fn content_from(value: &Value) -> Result<Vec<Content>, String> {
    let blocks: Vec<Content> =
        serde_json::from_value(value.clone()).map_err(|e| format!("unusable content: {e}"))?;
    if blocks
        .iter()
        .all(|block| matches!(block, Content::Text { .. } | Content::Image { .. }))
    {
        Ok(blocks)
    } else {
        Err("unusable content: a block that is neither text nor an image".into())
    }
}

fn texts(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl RunHooks for PluginRun {
    async fn tools(&mut self, _run: &RunContext<'_>) -> Vec<Arc<dyn AgentTool>> {
        self.tools
            .iter()
            .map(|info| {
                Arc::new(PluginTool {
                    plugin: self.plugin.clone(),
                    run_id: Some(self.run_id.clone()),
                    offered_as: info.name.clone(),
                    info: info.clone(),
                }) as Arc<dyn AgentTool>
            })
            .collect()
    }

    async fn on_input(&mut self, input: &InputContext<'_>) -> InputDecision {
        match self.ask(Hook::Input, json!({"text": input.text})).await {
            None => InputDecision::Pass,
            Some(Ok(answer)) => match answer["decision"].as_str() {
                Some("pass") => InputDecision::Pass,
                Some("reject") => InputDecision::Reject(reason_of(&answer)),
                other => InputDecision::Reject(
                    self.failed(Hook::Input, format!("unknown decision {other:?}")),
                ),
            },
            // An input check that cannot answer does not let the input in.
            Some(Err(e)) => InputDecision::Reject(self.failed(Hook::Input, e)),
        }
    }

    async fn before_model(&mut self, turn: &TurnContext<'_>) -> TurnDecision {
        if !self.plugin.info.has(Hook::BeforeModel) || self.not_started.is_some() {
            return TurnDecision::Continue;
        }
        let params = json!({
            "model": turn.model,
            "system_prompt": turn.system_prompt,
            "tools": turn.tools.iter().map(|tool| &tool.name).collect::<Vec<_>>(),
            "user_request": user_request_json(turn.user_request_parts(), turn.user_request()),
            "messages": self.messages(&turn.messages),
        });
        match self.ask(Hook::BeforeModel, params).await {
            None => TurnDecision::Continue,
            Some(Ok(answer)) => match answer["decision"].as_str() {
                Some("continue") => TurnDecision::Continue,
                Some("note") => match needed_text(&answer) {
                    Some(text) => TurnDecision::Note(text),
                    None => TurnDecision::Fail("before_model: `note` without `text`".into()),
                },
                Some("stop") => TurnDecision::Stop(reason_of(&answer)),
                Some("fail") => TurnDecision::Fail(reason_of(&answer)),
                other => TurnDecision::Fail(format!("before_model: unknown decision {other:?}")),
            },
            // A cancelled run is not the plugin's failure.
            Some(Err(CallError::Cancelled)) => TurnDecision::Continue,
            Some(Err(e)) => TurnDecision::Fail(format!("before_model: {e}")),
        }
    }

    async fn before_tool(&self, call: &ToolCallRequest<'_>) -> ToolDecision {
        if !self.plugin.info.has(Hook::BeforeTool) {
            return ToolDecision::Allow;
        }
        let params = json!({
            "call": call_json(call),
            "user_request": user_request_json(call.user_request_parts(), call.user_request()),
            "latest_user_text": call.latest_user_text(),
        });
        let deny = |why: String| {
            ToolDecision::Deny(format!(
                "plugin {} could not judge this call ({why}), so it was not run",
                self.plugin.info.name
            ))
        };
        match self.ask(Hook::BeforeTool, params).await {
            None => ToolDecision::Allow,
            Some(Ok(answer)) => match (
                answer["decision"].as_str(),
                answer
                    .get("arguments")
                    .filter(|arguments| !arguments.is_null()),
            ) {
                (Some("allow"), _) => ToolDecision::Allow,
                (Some("modify"), Some(arguments)) => ToolDecision::Modify(arguments.clone()),
                (Some("deny"), _) => ToolDecision::Deny(reason_of(&answer)),
                (other, _) => {
                    deny(self.failed(Hook::BeforeTool, format!("unusable decision {other:?}")))
                }
            },
            // A policy that cannot answer denies.
            Some(Err(e)) => deny(self.failed(Hook::BeforeTool, e)),
        }
    }

    async fn after_tool(
        &self,
        call: &ToolCallRequest<'_>,
        output: &mut ToolOutput,
    ) -> Result<(), ExtensionError> {
        if !self.plugin.info.has(Hook::AfterTool) {
            return Ok(());
        }
        let params = json!({
            "call": call_json(call),
            "output": {
                "content": output.result.content,
                "is_error": output.is_error,
                "details": output.result.details,
            },
        });
        let Some(answer) = self.ask(Hook::AfterTool, params).await else {
            return Ok(());
        };
        let answer = answer.map_err(|e| ExtensionError::new(format!("after_tool: {e}")))?;
        // Read the whole answer before changing anything: an answer that is
        // half usable must not leave the output half edited.
        let content = match answer.get("content").filter(|content| !content.is_null()) {
            Some(content) => Some(
                content_from(content)
                    .map_err(|e| ExtensionError::new(format!("after_tool: {e}")))?,
            ),
            None => None,
        };
        let is_error =
            match answer.get("is_error").filter(|flag| !flag.is_null()) {
                Some(flag) => Some(flag.as_bool().ok_or_else(|| {
                    ExtensionError::new("after_tool: `is_error` is not a boolean")
                })?),
                None => None,
            };
        if let Some(content) = content {
            output.result.content = content;
        }
        if let Some(details) = answer.get("details").filter(|details| !details.is_null()) {
            output.result.details = details.clone();
        }
        if let Some(is_error) = is_error {
            output.is_error = is_error;
        }
        Ok(())
    }

    async fn on_stop(&mut self, stop: &StopContext<'_>) -> StopDecision {
        if !self.plugin.info.has(Hook::Stop) || self.not_started.is_some() {
            return StopDecision::Accept;
        }
        let (answer_text, stop_reason) = match stop.answer {
            Message::Assistant {
                content,
                stop_reason,
                ..
            } => (
                texts(content),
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
        match self.ask(Hook::Stop, params).await {
            None => StopDecision::Accept,
            Some(Ok(answer)) => match answer["decision"].as_str() {
                Some("accept") => StopDecision::Accept,
                Some("continue") => match needed_text(&answer) {
                    Some(text) => StopDecision::Continue(text),
                    None => {
                        self.failed(Hook::Stop, "`continue` without `text`");
                        StopDecision::Accept
                    }
                },
                Some("fail") => StopDecision::Fail(reason_of(&answer)),
                other => {
                    self.failed(Hook::Stop, format!("unknown decision {other:?}"));
                    StopDecision::Accept
                }
            },
            Some(Err(e)) => {
                self.failed(Hook::Stop, e);
                StopDecision::Accept
            }
        }
    }

    fn on_event(&self, event: &AgentEvent) {
        let info = &self.plugin.info;
        let carrier = &self.plugin.carrier;
        if !info.has(Hook::Event)
            || self.not_started.is_some()
            || !carrier.carries_notifications()
            || carrier.closed().is_some()
        {
            return;
        }
        let Ok(event) = serde_json::to_value(event) else {
            return;
        };
        if let Some(wanted) = &info.events {
            let wanted_type = event
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|name| wanted.contains(name));
            if !wanted_type {
                return;
            }
        }
        self.plugin
            .carrier
            .notify("event", json!({"run_id": self.run_id, "event": event}));
    }

    fn take_failure(&self) -> Option<String> {
        self.failure.lock().unwrap().take()
    }

    async fn finish(&mut self, outcome: &RunOutcome) {
        // A run the plugin did not start has no end to tell it of.
        if !self.plugin.info.has(Hook::Run) || self.not_started.is_some() {
            return;
        }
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
        let ended = ask(
            &self.plugin.timings,
            &*self.plugin.carrier,
            "run/end",
            params,
            Some(RUN_END_LIMIT),
            None,
        );
        if let Err(e) = ended.await {
            tracing::warn!(plugin = %self.plugin.info.name, run_id = %self.run_id, "run/end: {e}");
        }
    }
}

/// A tool the plugin offers: to one run, or (no `run_id`) outside any.
struct PluginTool {
    plugin: Plugin,
    run_id: Option<String>,
    info: ToolInfo,
    /// The name the model sees: the tool's own, or one the host chose.
    offered_as: String,
}

impl Plugin {
    /// This plugin under `mode`, whatever it was made with: for a place that
    /// has a mode of its own.
    pub(crate) fn with_mode(mut self, mode: ExtensionMode) -> Self {
        self.mode = mode;
        self
    }

    /// One of this plugin's `initialize` tools under the name `offered_as`,
    /// for a host that offers it outside the plugin's hooks.
    pub(crate) fn tool_outside_runs(
        &self,
        info: &ToolInfo,
        offered_as: String,
    ) -> Arc<dyn AgentTool> {
        // Not `Send` on wasm32, where nothing is.
        #[allow(clippy::arc_with_non_send_sync)]
        let tool: Arc<dyn AgentTool> = Arc::new(PluginTool {
            plugin: self.clone(),
            run_id: None,
            info: info.clone(),
            offered_as,
        });
        tool
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl AgentTool for PluginTool {
    fn name(&self) -> &str {
        &self.offered_as
    }

    fn label(&self) -> &str {
        &self.offered_as
    }

    fn description(&self) -> &str {
        &self.info.description
    }

    fn parameters_schema(&self) -> Value {
        self.info.parameters.clone()
    }

    async fn execute(&self, params: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let name = &self.plugin.info.name;
        let mut request = json!({
            "call": {"id": ctx.tool_call_id, "name": self.info.name, "arguments": params},
        });
        // Left out, not null, for a tool offered outside the plugin's runs.
        if let Some(run_id) = &self.run_id {
            request["run_id"] = json!(run_id);
        }
        let limit = self.plugin.limits.tool;
        let answer = ask(
            &self.plugin.timings,
            &*self.plugin.carrier,
            "tool/call",
            request,
            limit,
            Some(&ctx.cancel),
        )
        .await
        .map_err(|e| match e {
            CallError::Cancelled => ToolError::Cancelled,
            other => ToolError::Failed(format!("plugin {name}: {other}")),
        })?;
        let unusable = |why: String| ToolError::Failed(format!("plugin {name}: {why}"));
        let content = match answer.get("content").filter(|content| !content.is_null()) {
            Some(content) => content_from(content).map_err(unusable)?,
            None => return Err(unusable("an unusable answer (no `content`)".into())),
        };
        let is_error = match answer.get("is_error").filter(|flag| !flag.is_null()) {
            Some(flag) => flag.as_bool().ok_or_else(|| {
                unusable("an unusable answer (`is_error` is not a boolean)".into())
            })?,
            None => false,
        };
        if is_error {
            let text = texts(&content);
            return Err(ToolError::Failed(if text.is_empty() {
                format!("plugin {name}: the tool failed without a message")
            } else {
                text
            }));
        }
        Ok(ToolResult {
            content,
            details: answer.get("details").cloned().unwrap_or(Value::Null),
        })
    }
}

//! Stateful Agent struct — wraps the agent loop with state management,
//! steering/follow-up queues, and abort support.

use crate::agent_loop::{
    agent_loop_continue_with_stats, agent_loop_with_stats, AfterTurnFn, AgentLoopConfig,
    BeforeTurnFn, OnErrorFn,
};
use crate::context::{CompactionStrategy, ContextConfig, ExecutionLimits};
use crate::mcp::{HttpTransport, McpClient, McpError, McpToolAdapter};
use crate::provider::{ModelConfig, StreamProvider};
use crate::rt::JoinHandle;
use crate::types::*;
#[cfg(feature = "native")]
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Queue mode for steering and follow-up messages
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueMode {
    /// Deliver one message per turn
    OneAtATime,
    /// Deliver all queued messages at once
    All,
}

/// What a run's task hands back: the agent's tools, its history, and the
/// run's spend.
type RunReturn = (Vec<Box<dyn AgentTool>>, Vec<AgentMessage>, SessionStats);

/// A change to the agent's tools or history.
enum PendingEdit {
    Tools(Vec<Box<dyn AgentTool>>),
    Append(AgentMessage),
    Replace(Vec<AgentMessage>),
}

/// A spawned run not yet joined, with the changes made while it was out:
/// the run hands its tools and history back when joined, and the changes are
/// applied on top then. Together, so changes cannot outlive their run.
struct PendingRun {
    handle: JoinHandle<RunReturn>,
    edits: Edits,
}

/// The changes made while a run was out, folded as they come: the last tool
/// list and the last history replacement win, and messages appended after
/// that replacement follow it. Tool and history changes are independent, so
/// this is what replaying them in order would give.
#[derive(Default)]
struct Edits {
    tools: Option<Vec<Box<dyn AgentTool>>>,
    history: Option<Vec<AgentMessage>>,
    appended: Vec<AgentMessage>,
}

impl Edits {
    fn add(&mut self, edit: PendingEdit) {
        match edit {
            PendingEdit::Tools(tools) => self.tools = Some(tools),
            PendingEdit::Replace(msgs) => {
                self.history = Some(msgs);
                self.appended.clear();
            }
            PendingEdit::Append(msg) => self.appended.push(msg),
        }
    }
}

/// The main Agent. Owns state, tools, and provider.
pub struct Agent {
    // State
    pub system_prompt: String,
    pub model: String,
    pub api_key: String,
    pub thinking_level: ThinkingLevel,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    model_config: Option<ModelConfig>,
    messages: Vec<AgentMessage>,
    tools: Vec<Box<dyn AgentTool>>,
    // Consulted at the start of every run (and mid-run when one's generation
    // moves); their tools are appended after `tools` for that run only (see
    // `tool_source`).
    tool_sources: Vec<Arc<dyn crate::tool_source::ToolSource>>,
    provider: Arc<dyn StreamProvider>,
    /// Whether `provider` was supplied explicitly by the caller (`new` /
    /// `from_provider`) rather than resolved from a registry (`from_config`).
    /// `set_model` uses this to avoid silently discarding a caller's provider.
    provider_is_explicit: bool,

    // Queues (shared with the loop via Arc<Mutex>)
    steering_queue: Arc<Mutex<Vec<AgentMessage>>>,
    follow_up_queue: Arc<Mutex<Vec<AgentMessage>>>,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,

    // Context, limits & caching
    pub context_config: Option<ContextConfig>,
    context_management_disabled: bool,
    pub execution_limits: Option<ExecutionLimits>,
    pub cache_config: CacheConfig,
    /// Shared key-value store. Truncated tool output is stashed here, and the
    /// `shared_state` tool is registered for the run so the model can fetch it.
    ///
    /// Prefer [`with_shared_state`](Self::with_shared_state); registration
    /// happens when the run's tool list is assembled, so setting this field
    /// directly works too.
    pub shared_state: Option<crate::shared_state::SharedState>,
    pub tool_execution: ToolExecutionStrategy,
    pub retry_config: crate::retry::RetryConfig,
    max_retry_after: Option<std::time::Duration>,
    rate_limit_window: Option<std::time::Duration>,

    // Lifecycle callbacks
    before_turn: Option<BeforeTurnFn>,
    after_turn: Option<AfterTurnFn>,
    on_error: Option<OnErrorFn>,

    // Input filters
    input_filters: Vec<Arc<dyn InputFilter>>,

    // Tool middleware (permissions/policy hooks)
    tool_middleware: Vec<Arc<dyn ToolMiddleware>>,
    extensions: Vec<Arc<dyn crate::Extension>>,
    tree_extensions: Vec<Arc<dyn crate::Extension>>,
    max_stop_continues: usize,
    run_label: Option<String>,
    inherited_extensions: Vec<Arc<dyn crate::Extension>>,
    depth: usize,
    delegated_by: Option<String>,
    parent_run_id: Option<String>,

    // Per-turn hooks (transient notes on the latest user turn)
    turn_hooks: Vec<Arc<dyn TurnHook>>,

    // Decision model integration (feature `decision`): the skills it may
    // hint at, the advisory settings, and whether the tool gate is on.
    #[cfg(feature = "decision")]
    skills: crate::skills::SkillSet,
    #[cfg(feature = "decision")]
    decision: Option<crate::decision::Advisory>,
    #[cfg(feature = "decision")]
    tool_gate: Option<crate::decision::ToolGate>,

    // Custom compaction strategy
    compaction_strategy: Option<Arc<dyn CompactionStrategy>>,

    // Control
    cancel: Option<CancellationToken>,
    is_streaming: bool,

    // Pending completion from a spawned agent loop
    pending_completion: Option<PendingRun>,

    // Everything this agent's runs spent since construction or `reset`: its
    // own turns plus, in `sub_agents`, what they delegated. Accumulated from
    // each run's `SessionStats`, never derived from history (see
    // `total_cost_usd`).
    spend: SessionStats,
}

/// Error building an [`Agent`] from a [`ModelConfig`] and a registry.
///
/// Only returned by [`Agent::from_config_with`] /
/// [`SubAgentTool::from_config_with`](crate::SubAgentTool::from_config_with);
/// the built-in `from_config` uses a complete registry and cannot fail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AgentBuildError {
    /// The registry has no provider registered for the config's protocol.
    #[error(
        "no provider registered for protocol {0}; register one on the \
         ProviderRegistry or use Agent::from_provider with an explicit provider"
    )]
    NoProviderForProtocol(crate::provider::ApiProtocol),
}

/// Error from [`Agent::prompt_structured`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StructuredPromptError {
    /// The run produced no assistant text to parse. Only messages produced by
    /// this call are considered — earlier history is never scanned.
    #[error("model returned no output to parse")]
    NoOutput,
    /// The provider call itself failed (auth, network, rate limits, a
    /// schema-induced 400, ...), or the response ended as
    /// [`StopReason::Refusal`] — the model declined, or a content filter
    /// stopped it. Retrying the parse is pointless; the message carries the
    /// underlying provider error or the refusal explanation (the assistant
    /// message's `error_message`, which includes the model's refusal text
    /// when it gave one).
    #[error("provider error during structured prompt: {message}")]
    Provider { message: String },
    /// The model's output did not deserialize into the requested type.
    /// `raw` carries the model's text so callers can retry or salvage.
    #[error("failed to parse structured output: {source}; raw output: {raw}")]
    Parse {
        #[source]
        source: serde_json::Error,
        raw: String,
    },
}

/// What a run starts from: new prompt messages, or the current history.
enum RunInput {
    Prompt(Vec<AgentMessage>),
    Continue,
}

impl Agent {
    /// Construct from an explicit provider, then configure with
    /// [`with_model`](Self::with_model) / [`with_api_key`](Self::with_api_key).
    ///
    /// Prefer [`from_config`](Self::from_config) (provider + env key resolved
    /// from one `ModelConfig`) or [`from_provider`](Self::from_provider) for a
    /// custom provider; both avoid the provider↔config mismatch this
    /// constructor allows.
    #[doc(hidden)]
    #[deprecated(
        since = "0.10.0",
        note = "use Agent::from_config(config) — provider + env key resolved \
                automatically — or Agent::from_provider(provider, config) for a \
                custom provider; will be removed in 1.0"
    )]
    pub fn new(provider: impl StreamProvider + 'static) -> Self {
        Self::with_provider_arc(Arc::new(provider))
    }

    /// Build an [`Agent`] from a [`ModelConfig`], selecting the built-in
    /// provider for the config's protocol and resolving the API key from the
    /// provider-conventional environment variable.
    ///
    /// This is the primary constructor: the model id, provider, context
    /// window, and pricing all come from the one `ModelConfig`, so there's no
    /// provider↔config mismatch to get wrong and no model id to pass twice.
    /// An explicit key set later via [`with_api_key`](Self::with_api_key)
    /// always overrides the environment.
    ///
    /// ```no_run
    /// use yoagent::{Agent, provider::ModelConfig};
    /// // provider auto-selected from config.api; key from ANTHROPIC_API_KEY
    /// let agent = Agent::from_config(ModelConfig::anthropic("claude-sonnet-5", "Sonnet 5"));
    /// ```
    ///
    /// # Panics
    ///
    /// Never panics — the default registry covers every [`ApiProtocol`]
    /// variant (enforced by a unit test). Use
    /// [`from_config_with`](Self::from_config_with) with a custom registry
    /// when a protocol may be unregistered and you want a `Result` instead.
    ///
    /// [`ApiProtocol`]: crate::provider::ApiProtocol
    pub fn from_config(config: ModelConfig) -> Self {
        Self::from_config_with(&crate::provider::ProviderRegistry::default(), config)
            .expect("default registry covers all built-in protocols")
    }

    /// Like [`from_config`](Self::from_config) but resolves the provider from a
    /// caller-supplied registry, returning an error if the config's protocol
    /// isn't registered.
    pub fn from_config_with(
        registry: &crate::provider::ProviderRegistry,
        config: ModelConfig,
    ) -> Result<Self, AgentBuildError> {
        let provider = registry
            .resolve(&config.api)
            .ok_or(AgentBuildError::NoProviderForProtocol(config.api))?;
        let mut agent = Self::with_provider_arc(provider).configured_for(config);
        // The provider came from the registry, not the caller — set_model may
        // safely re-resolve it on a model switch.
        agent.provider_is_explicit = false;
        Ok(agent)
    }

    /// Build an [`Agent`] from an explicit provider plus its [`ModelConfig`].
    ///
    /// The escape hatch for custom [`StreamProvider`] implementations that
    /// aren't in any registry (including test doubles — pair with
    /// [`ModelConfig::mock`](crate::provider::ModelConfig::mock)). The config
    /// is still required so the model id, context window, and pricing stay
    /// defined together; the API key is resolved from the environment unless
    /// set explicitly.
    pub fn from_provider(provider: impl StreamProvider + 'static, config: ModelConfig) -> Self {
        Self::with_provider_arc(Arc::new(provider)).configured_for(config)
    }

    /// Re-price this agent's model config against the process-wide price
    /// table now — [`ModelConfig::reprice`] on the stored config. For an
    /// agent built before
    /// `prices::enable_live`,
    /// [`global::install_override`](crate::provider::prices::global::install_override)
    /// or [`global::install_fetched`](crate::provider::prices::global::install_fetched):
    /// constructors resolve prices when they run, so either install prices
    /// before building the config, or call this afterwards.
    ///
    /// Same rules as [`ModelConfig::reprice`]: it applies only to a config a
    /// first-party pricing constructor built, may set the cost to `None`, and
    /// replaces a cost you set yourself. Affects runs started after this
    /// call; a run already in flight keeps the rates it started with.
    /// [`session_cost_usd`](Self::session_cost_usd) prices the whole history
    /// at the current rates, so it changes immediately.
    ///
    /// Also re-prices the compaction strategy's own model
    /// ([`CompactionStrategy::reprice`]: an
    /// [`LlmCompaction`](crate::LlmCompaction)'s summarizer), from its next
    /// request on. Not reached: decision models (priced when built) and the
    /// models of [`SubAgentTool`](crate::SubAgentTool)s, which are shared
    /// and immutable once registered — call
    /// [`SubAgentTool::reprice`](crate::SubAgentTool::reprice) before
    /// registering one.
    pub fn reprice(&mut self) {
        if let Some(config) = self.model_config.take() {
            self.model_config = Some(config.reprice());
        }
        if let Some(strategy) = &self.compaction_strategy {
            strategy.reprice();
        }
    }

    /// Switch the model mid-session, re-resolving the environment API key from
    /// the new config's provider (an explicit key set via
    /// [`with_api_key`](Self::with_api_key) is preserved, since the key is
    /// resolved lazily and an explicit one always wins).
    ///
    /// Provider handling depends on how the agent was built:
    /// - Built with [`from_config`](Self::from_config): the built-in provider
    ///   for the new protocol is selected from the default registry.
    /// - Built with an **explicit** provider ([`from_provider`](Self::from_provider),
    ///   or the deprecated `new`): that provider is **kept** — it is never
    ///   silently replaced — and a warning is logged if it may not serve the
    ///   new protocol. Reconstruct with `from_provider` to change providers.
    pub fn set_model(&mut self, config: ModelConfig) {
        if self.provider_is_explicit {
            tracing::warn!(
                "set_model: keeping the explicitly-supplied provider; it may not \
                 serve the new protocol {}. Reconstruct with from_provider to \
                 change providers.",
                config.api
            );
        } else if let Some(provider) =
            crate::provider::ProviderRegistry::default().resolve(&config.api)
        {
            self.provider = provider;
        } else {
            tracing::warn!(
                "set_model: no built-in provider for protocol {}; keeping the \
                 previous provider, which will not match the new model.",
                config.api
            );
        }
        config.warn_if_default_limits();
        self.model = config.id.clone();
        self.model_config = Some(config);
    }

    /// Apply a `ModelConfig` to a freshly-constructed agent: set the model id
    /// and stash the config (provider is already wired). Key stays lazily
    /// resolved from the config's provider env var unless set explicitly.
    fn configured_for(mut self, config: ModelConfig) -> Self {
        config.warn_if_default_limits();
        self.model = config.id.clone();
        self.model_config = Some(config);
        self
    }

    fn with_provider_arc(provider: Arc<dyn StreamProvider>) -> Self {
        Self {
            system_prompt: String::new(),
            model: String::new(),
            api_key: String::new(),
            thinking_level: ThinkingLevel::Off,
            max_tokens: None,
            temperature: None,
            model_config: None,
            messages: Vec::new(),
            tools: Vec::new(),
            tool_sources: Vec::new(),
            provider,
            // Explicit by default (new / from_provider); from_config_with
            // flips this to false after resolving from the registry.
            provider_is_explicit: true,
            steering_queue: Arc::new(Mutex::new(Vec::new())),
            follow_up_queue: Arc::new(Mutex::new(Vec::new())),
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            context_config: None,
            context_management_disabled: false,
            execution_limits: Some(ExecutionLimits::default()),
            cache_config: CacheConfig::default(),
            shared_state: None,
            tool_execution: ToolExecutionStrategy::default(),
            retry_config: crate::retry::RetryConfig::default(),
            max_retry_after: None,
            rate_limit_window: None,
            before_turn: None,
            after_turn: None,
            on_error: None,
            input_filters: Vec::new(),
            tool_middleware: Vec::new(),
            extensions: Vec::new(),
            tree_extensions: Vec::new(),
            max_stop_continues: crate::extension::DEFAULT_MAX_STOP_CONTINUES,
            run_label: None,
            inherited_extensions: Vec::new(),
            depth: 0,
            delegated_by: None,
            parent_run_id: None,
            turn_hooks: Vec::new(),
            #[cfg(feature = "decision")]
            skills: crate::skills::SkillSet::empty(),
            #[cfg(feature = "decision")]
            decision: None,
            #[cfg(feature = "decision")]
            tool_gate: None,
            compaction_strategy: None,
            cancel: None,
            is_streaming: false,
            pending_completion: None,
            spend: SessionStats::default(),
        }
    }

    // -- Builder-style setters --

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    #[doc(hidden)]
    #[deprecated(
        since = "0.10.0",
        note = "the model id now comes from the ModelConfig passed to \
                Agent::from_config / from_provider; will be removed in 1.0"
    )]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = key.into();
        self
    }

    pub fn with_thinking(mut self, level: ThinkingLevel) -> Self {
        self.thinking_level = level;
        self
    }

    pub fn with_tools(mut self, tools: Vec<Box<dyn AgentTool>>) -> Self {
        // Through the same path as `set_tools`, so a run still out cannot
        // overwrite it when joined.
        self.edit(PendingEdit::Tools(tools));
        self
    }

    /// Add a [`ToolSource`](crate::ToolSource): tools resolved at the start
    /// of every run (each `prompt*` and `continue_loop*` call) — and again
    /// before a later request of the run when the source's
    /// [`generation`](crate::ToolSource::generation) moved — and offered
    /// alongside this agent's own tools for that run only.
    ///
    /// For tool sets that change while the agent lives — plugins loaded and
    /// unloaded, an MCP server that reconnects. Several sources may be
    /// added; they are consulted in installation order. On a name
    /// collision the agent's own tools win, then earlier sources; each
    /// dropped duplicate is logged. See [`tool_source`](crate::tool_source)
    /// for the full contract.
    pub fn with_tool_source(
        mut self,
        source: impl crate::tool_source::ToolSource + 'static,
    ) -> Self {
        self.tool_sources.push(Arc::new(source));
        self
    }

    #[doc(hidden)]
    #[deprecated(
        since = "0.10.0",
        note = "pass the ModelConfig to Agent::from_config(config) or \
                from_provider(provider, config) instead; will be removed in 1.0"
    )]
    pub fn with_model_config(mut self, config: ModelConfig) -> Self {
        self.model_config = Some(config);
        self
    }

    pub fn with_max_tokens(mut self, max: u32) -> Self {
        self.max_tokens = Some(max);
        self
    }

    /// Set the sampling temperature. It is not sent to a model whose
    /// [`ModelConfig::accepts_sampling_params`] is off — a Claude model from
    /// 4.7 on (Fable, Opus 4.7+, Sonnet 5, Haiku 5.5, …) or a GPT-6 model
    /// rejects it with a 400, and Gemini 3.6 and later ignore it. The flag
    /// is read from the run's `ModelConfig`; with none
    /// (`Agent::new` without `with_model_config`), the temperature is sent
    /// as given.
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn with_context_config(mut self, config: ContextConfig) -> Self {
        self.context_config = Some(config);
        self
    }

    /// Take the tool list for a run, injecting `shared_state` when a store is
    /// configured.
    ///
    /// Injection happens here rather than in `with_shared_state` so that
    /// neither a repeat call (duplicate tool names are a provider 400) nor a
    /// later `with_tools` (which replaces the vector) can desynchronise the
    /// tool from the sink. A marker naming a tool the model cannot see is the
    /// failure this ordering prevents.
    ///
    /// `sourced` are this run's [`ToolSource`](crate::ToolSource) tools
    /// (see [`collect_sourced_tools`](Self::collect_sourced_tools)); they are
    /// appended after the static ones, which win a name collision. Returns
    /// the list and how many leading entries are the agent's own — the run's
    /// list is truncated back to that length before it is stored again, so
    /// sourced tools never outlive their run.
    fn take_tools(
        &mut self,
        sourced: &mut crate::tool_source::Sourced,
    ) -> (Vec<Box<dyn AgentTool>>, usize) {
        let mut tools = std::mem::take(&mut self.tools);
        if let Some(state) = &self.shared_state {
            if !tools.iter().any(|t| t.name() == "shared_state") {
                tools.push(Box::new(crate::tools::SharedStateTool::new(state.clone())));
            }
        }
        let own = tools.len();
        sourced.merge_into(&mut tools);
        (tools, own)
    }

    /// Ask every [`ToolSource`](crate::ToolSource) for this run's tools.
    ///
    /// Awaited before any agent state is touched, so a caller that drops the
    /// prompt future here leaves the agent as it was.
    async fn collect_sourced_tools(&self) -> crate::tool_source::Sourced {
        if self.tool_sources.is_empty() {
            return crate::tool_source::Sourced::default();
        }
        crate::tool_source::collect(&self.tool_sources).await
    }

    /// Attach a shared key-value store.
    ///
    /// Two things follow. The `shared_state` tool is registered, so the model
    /// can read and write the store — `SharedState` was always described as a
    /// parent↔sub-agent medium, but until now only `SubAgentTool` wired it, so
    /// a parent could populate it and never read it back.
    ///
    /// And truncated tool output is stashed here: head-tail truncation
    /// currently discards the middle irrecoverably, and with a store attached
    /// the marker names a key the model can fetch instead.
    pub fn with_shared_state(mut self, state: crate::shared_state::SharedState) -> Self {
        // Only the field. The tool is injected where the tool list is
        // assembled, mirroring `SubAgentTool` — pushing here would double a
        // second call (providers reject duplicate tool names with a 400), and
        // a later `with_tools` would replace the vector, silently dropping the
        // tool while leaving the sink set. That combination is the worst one:
        // markers would name a tool the model cannot see.
        self.shared_state = Some(state);
        self
    }

    pub fn with_cache_config(mut self, config: CacheConfig) -> Self {
        self.cache_config = config;
        self
    }

    pub fn with_tool_execution(mut self, strategy: ToolExecutionStrategy) -> Self {
        self.tool_execution = strategy;
        self
    }

    pub fn with_retry_config(mut self, config: crate::retry::RetryConfig) -> Self {
        self.retry_config = config;
        self
    }

    /// The longest server-requested wait (a rate limit's `Retry-After`)
    /// this agent's runs retry after: a retryable error asking for longer
    /// ends the turn at once as an `Error` naming the wait, instead of
    /// retrying (likely into the same limit); a wait equal to it is retried.
    /// It only decides whether to give up at once: every wait still made is
    /// capped at `retry_config.max_delay_ms` (30 s by default; not under
    /// [`with_rate_limit_window`](Self::with_rate_limit_window)). Errors that
    /// name no wait are retried as usual. Off by default. See
    /// [`AgentLoopConfig::max_retry_after`](crate::agent_loop::AgentLoopConfig::max_retry_after).
    pub fn with_max_retry_after(mut self, max: std::time::Duration) -> Self {
        self.max_retry_after = Some(max);
        self
    }

    /// A time budget for rate limits, separate from
    /// `retry_config.max_retries`: a turn's rate limits (429, overloads) are
    /// retried for up to `window` from its first one, a wait the server names
    /// is made in full when it fits what is left (not capped at
    /// `max_delay_ms`), and `max_retries` counts only network errors. A named
    /// wait that does not fit, or a limit that outlasts the window, ends the
    /// turn as an `Error` saying so. Off by default: rate limits then share
    /// `max_retries`. See
    /// [`AgentLoopConfig::rate_limit_window`](crate::agent_loop::AgentLoopConfig::rate_limit_window).
    pub fn with_rate_limit_window(mut self, window: std::time::Duration) -> Self {
        self.rate_limit_window = Some(window);
        self
    }

    /// Load skills and append their index to the system prompt.
    ///
    /// The skills index is appended as XML per the [AgentSkills standard](https://agentskills.io).
    /// The agent can then read individual SKILL.md files using the `read_file` tool
    /// when it decides a skill is relevant.
    pub fn with_skills(mut self, skills: crate::skills::SkillSet) -> Self {
        let prompt_fragment = skills.format_for_prompt();
        #[cfg(feature = "decision")]
        self.skills.merge(skills);
        if !prompt_fragment.is_empty() {
            if self.system_prompt.is_empty() {
                self.system_prompt = prompt_fragment;
            } else {
                self.system_prompt = format!("{}\n\n{}", self.system_prompt, prompt_fragment);
            }
        }
        self
    }

    pub fn with_execution_limits(mut self, limits: ExecutionLimits) -> Self {
        self.execution_limits = Some(limits);
        self
    }

    pub fn with_messages(mut self, msgs: Vec<AgentMessage>) -> Self {
        // As `replace_messages`.
        self.edit(PendingEdit::Replace(msgs));
        self
    }

    pub fn on_before_turn(
        mut self,
        f: impl Fn(&[AgentMessage], usize) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.before_turn = Some(Arc::new(f));
        self
    }

    pub fn on_after_turn(
        mut self,
        f: impl Fn(&[AgentMessage], &Usage) + Send + Sync + 'static,
    ) -> Self {
        self.after_turn = Some(Arc::new(f));
        self
    }

    pub fn on_error(mut self, f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.on_error = Some(Arc::new(f));
        self
    }

    /// Add an input filter. Filters run in order on user messages before the LLM call.
    pub fn with_input_filter(mut self, filter: impl InputFilter + 'static) -> Self {
        self.input_filters.push(Arc::new(filter));
        self
    }

    /// Add an input filter that awaits (a moderation API, a classifier). It
    /// runs in the same list and order as [`with_input_filter`](Self::with_input_filter)
    /// filters, with the same [`FilterResult`] semantics.
    pub fn with_async_input_filter(mut self, filter: impl AsyncInputFilter + 'static) -> Self {
        self.input_filters.push(Arc::new(AsyncFilter::new(filter)));
        self
    }

    /// Add a [`TurnHook`]: awaited before every LLM request, it may append
    /// one note to that request's latest user turn (never to the system
    /// prompt, never stored in history).
    pub fn with_turn_hook(mut self, hook: impl TurnHook + 'static) -> Self {
        self.turn_hooks.push(Arc::new(hook));
        self
    }

    /// Attach a decision model, enabling the **advisory** features only —
    /// they can never block anything. **They need skills or many tools:**
    /// with no skills and fewer than 40 tools this does nothing and sends
    /// nothing.
    ///
    /// - a skill hint (with [`with_skills`](Self::with_skills)): at most one
    ///   line naming the skill that fits the request, when confident;
    /// - a tool hint (with 40+ tools): one line naming the few most relevant
    ///   tools. A hint only; no tool is ever removed.
    ///
    /// The hint is appended to the request's latest user turn (never to the
    /// system prompt, never stored), so the cached prefix is untouched. At
    /// most one decision request per user request (memoized across its
    /// tool-calling turns), with a 2 s limit; on any failure the agent warns
    /// and continues exactly as without a model. Requests and spend are
    /// reported in [`SessionStats::decision`]. Tune it with
    /// [`with_decision_advisory`](Self::with_decision_advisory); block
    /// risky tool calls with [`with_tool_gate`](Self::with_tool_gate).
    ///
    /// Hosted decision models see the user's request (and, for a short reply
    /// to an assistant question, that assistant text and the user's earlier
    /// request) and the skill and tool descriptions.
    #[cfg(feature = "decision")]
    #[cfg_attr(docsrs, doc(cfg(feature = "decision")))]
    pub fn with_decision_model(self, model: crate::decision::DecisionModel) -> Self {
        self.with_decision_advisory(crate::decision::Advisory::new(model))
    }

    /// [`with_decision_model`](Self::with_decision_model) with explicit
    /// advisory settings (thresholds, timeout, which hints run).
    #[cfg(feature = "decision")]
    #[cfg_attr(docsrs, doc(cfg(feature = "decision")))]
    pub fn with_decision_advisory(mut self, advisory: crate::decision::Advisory) -> Self {
        self.decision = Some(advisory);
        self
    }

    /// Gate every tool call on a decision model — a blocking feature, so a
    /// separate opt-in from [`with_decision_model`](Self::with_decision_model):
    ///
    /// ```ignore
    /// agent.with_tool_gate(ToolGate::new(DecisionModel::jev()))
    /// ```
    ///
    /// Calls that look destructive and not clearly requested are denied with
    /// a reason the model sees (see [`ToolGate`](crate::decision::ToolGate)
    /// for the questions and thresholds).
    ///
    /// - **Fails closed:** a decision-model error, timeout, or malformed
    ///   answer denies the call.
    /// - **Runs last**, after every middleware and extension, whenever you
    ///   add them, so it judges the arguments that will actually run.
    ///   (Installing a `ToolGate` with
    ///   [`with_tool_middleware`](Self::with_tool_middleware) is deprecated:
    ///   it then runs before every extension and before any middleware added
    ///   after it, so arguments either rewrites are never judged.)
    /// - **This agent only:** calls made inside a
    ///   [`SubAgentTool`](crate::SubAgentTool) are not covered; give it its
    ///   own gate, where the "user request" is the task text this agent
    ///   wrote, or install the gate with
    ///   [`with_tree_extension`](Self::with_tree_extension) to cover every
    ///   delegated run.
    /// - Requests and spend are reported in [`SessionStats::decision`].
    ///
    /// Defence in depth, not a security boundary — injected content can
    /// steer the decision.
    #[cfg(feature = "decision")]
    #[cfg_attr(docsrs, doc(cfg(feature = "decision")))]
    pub fn with_tool_gate(mut self, gate: crate::decision::ToolGate) -> Self {
        self.tool_gate = Some(gate);
        self
    }

    /// Screen every prompt with a decision model before it reaches the LLM
    /// — a blocking feature, so an explicit opt-in:
    ///
    /// ```ignore
    /// agent.with_input_guard(InputGuard::new(DecisionModel::jev()))
    /// ```
    ///
    /// One batched request of yes/no checks per prompt (by default: an
    /// attempt to override the agent's instructions, and a request for
    /// clearly harmful help; see [`InputGuard`](crate::decision::InputGuard)).
    /// A hit rejects the input: the run ends with
    /// [`AgentEvent::InputRejected`] naming the check.
    ///
    /// - **Fails closed:** a decision-model error or timeout (3 s) rejects
    ///   the input; `InputGuard::with_fail_open` opts out.
    /// - Installed as an extension: it screens after every input filter
    ///   ([`with_input_filter`](Self::with_input_filter),
    ///   [`with_async_input_filter`](Self::with_async_input_filter)).
    /// - Input with no text (an image-only prompt) passes unscreened;
    ///   steering and follow-up messages are not screened (`on_input`, like
    ///   the input filters, sees a run's prompts only).
    /// - The input text is sent to the decision model's backend. Requests
    ///   and spend are reported in [`SessionStats::decision`].
    ///
    /// Defence in depth, not a security boundary.
    ///
    /// # Panics
    ///
    /// When the guard has no checks (`without_default_checks()` and none
    /// added): a blocking guard that checks nothing is a setup mistake.
    #[cfg(feature = "decision")]
    #[cfg_attr(docsrs, doc(cfg(feature = "decision")))]
    pub fn with_input_guard(self, guard: crate::decision::InputGuard) -> Self {
        guard.assert_has_checks();
        self.with_extension(guard)
    }

    /// Add an [`Extension`](crate::Extension) for this agent's runs (see
    /// [`crate::extension`]). Extensions run in installation order, after the
    /// tree extensions and after the older hooks (middleware, filters).
    pub fn with_extension(mut self, extension: impl crate::Extension + 'static) -> Self {
        self.extensions.push(Arc::new(extension));
        self
    }

    /// Add an [`Extension`](crate::Extension) for this agent's runs **and
    /// every run they delegate to**, at any depth: host policy (permissions,
    /// deny rules, redaction, audit, a budget across the tree). A child runs
    /// it ahead of its own extensions and cannot remove it. Its tools are not
    /// offered to child runs.
    pub fn with_tree_extension(mut self, extension: impl crate::Extension + 'static) -> Self {
        self.tree_extensions.push(Arc::new(extension));
        self
    }

    /// How many times per run an extension's `on_stop` may continue it
    /// (default [`DEFAULT_MAX_STOP_CONTINUES`](crate::extension::DEFAULT_MAX_STOP_CONTINUES)).
    pub fn with_max_stop_continues(mut self, max: usize) -> Self {
        self.max_stop_continues = max;
        self
    }

    /// The host's label for this agent's runs (a session id, say), passed to
    /// extensions as [`RunContext::label`](crate::extension::RunContext::label).
    pub fn with_run_label(mut self, label: impl Into<String>) -> Self {
        self.run_label = Some(label.into());
        self
    }

    /// Make this agent's runs delegated runs of the tool call `ctx` belongs
    /// to: the calling run's tree extensions apply (ahead of this agent's
    /// own, their tools not offered), at the delegation's depth and under the
    /// calling run's label unless this agent has one. What a custom
    /// delegation tool that runs an `Agent` calls; see
    /// [`AgentLoopConfig::delegated_from`].
    pub fn delegated_from(mut self, ctx: &ToolContext) -> Self {
        self.inherited_extensions = ctx.tree_extensions().to_vec();
        self.depth = ctx.delegation_depth();
        self.delegated_by = ctx.delegation.call_id.clone();
        self.parent_run_id = ctx.delegation.parent_run_id.clone();
        if self.run_label.is_none() {
            self.run_label = ctx.run_label().map(String::from);
        }
        self
    }

    /// Add a tool middleware — an async approve/deny/modify hook that gates
    /// every tool call (see [`ToolMiddleware`]). Middleware run in
    /// installation order; each may rewrite the arguments seen by later ones,
    /// and the first `Deny` turns the call into an error tool result carrying
    /// the reason (the LLM sees it and adapts — the loop continues).
    pub fn with_tool_middleware(mut self, middleware: impl ToolMiddleware + 'static) -> Self {
        self.tool_middleware.push(Arc::new(middleware));
        self
    }

    /// Set a custom compaction strategy. When set, replaces the default
    /// `compact_messages()` call during context compaction.
    pub fn with_compaction_strategy(mut self, strategy: impl CompactionStrategy + 'static) -> Self {
        self.compaction_strategy = Some(Arc::new(strategy));
        self
    }

    /// Add a sub-agent tool. The sub-agent runs its own `agent_loop()` when invoked.
    pub fn with_sub_agent(mut self, sub: crate::sub_agent::SubAgentTool) -> Self {
        self.tools.push(Box::new(sub));
        self
    }

    /// Disable automatic context compaction and execution limits.
    /// This takes precedence over auto-derivation from `ModelConfig.context_window`.
    pub fn without_context_management(mut self) -> Self {
        self.context_config = None;
        self.context_management_disabled = true;
        self.execution_limits = None;
        self
    }

    // -- OpenAPI integration --

    /// Load tools from an OpenAPI spec file and add them to the agent.
    #[cfg(feature = "openapi")]
    pub async fn with_openapi_file(
        mut self,
        path: impl AsRef<std::path::Path>,
        config: crate::openapi::OpenApiConfig,
        filter: &crate::openapi::OperationFilter,
    ) -> Result<Self, crate::openapi::OpenApiError> {
        let adapters = crate::openapi::OpenApiToolAdapter::from_file(path, config, filter).await?;
        for adapter in adapters {
            self.tools.push(Box::new(adapter));
        }
        Ok(self)
    }

    /// Fetch an OpenAPI spec from a URL and add its tools to the agent.
    #[cfg(feature = "openapi")]
    pub async fn with_openapi_url(
        mut self,
        url: &str,
        config: crate::openapi::OpenApiConfig,
        filter: &crate::openapi::OperationFilter,
    ) -> Result<Self, crate::openapi::OpenApiError> {
        let adapters = crate::openapi::OpenApiToolAdapter::from_url(url, config, filter).await?;
        for adapter in adapters {
            self.tools.push(Box::new(adapter));
        }
        Ok(self)
    }

    /// Parse an OpenAPI spec string and add its tools to the agent.
    #[cfg(feature = "openapi")]
    pub fn with_openapi_spec(
        mut self,
        spec_str: &str,
        config: crate::openapi::OpenApiConfig,
        filter: &crate::openapi::OperationFilter,
    ) -> Result<Self, crate::openapi::OpenApiError> {
        let adapters = crate::openapi::OpenApiToolAdapter::from_str(spec_str, config, filter)?;
        for adapter in adapters {
            self.tools.push(Box::new(adapter));
        }
        Ok(self)
    }

    // -- MCP integration --

    /// Connect to an MCP server via stdio and add its tools to the agent.
    /// Native hosts only. To start it in its own process group, or keep the
    /// host's variables (provider keys) from it, use
    /// [`with_mcp_server_stdio_with`](Self::with_mcp_server_stdio_with).
    #[cfg(feature = "native")]
    #[cfg_attr(docsrs, doc(cfg(feature = "native")))]
    pub async fn with_mcp_server_stdio(
        self,
        command: &str,
        args: &[&str],
        env: Option<HashMap<String, String>>,
    ) -> Result<Self, McpError> {
        self.with_mcp_server_stdio_with(command, args, env, crate::mcp::StdioOptions::default())
            .await
    }

    /// [`with_mcp_server_stdio`](Self::with_mcp_server_stdio), started as
    /// `options` says: a process group of its own, the host's provider keys
    /// unset (`StdioOptions::new().env_remove_all(provider::api_key_variables())`),
    /// an allow-list of variables. Native hosts only.
    #[cfg(feature = "native")]
    #[cfg_attr(docsrs, doc(cfg(feature = "native")))]
    pub async fn with_mcp_server_stdio_with(
        mut self,
        command: &str,
        args: &[&str],
        env: Option<HashMap<String, String>>,
        options: crate::mcp::StdioOptions,
    ) -> Result<Self, McpError> {
        let client = McpClient::connect_stdio_with(command, args, env, options).await?;
        let client = Arc::new(tokio::sync::Mutex::new(client));
        let adapters = McpToolAdapter::from_client(client).await?;
        for adapter in adapters {
            self.tools.push(Box::new(adapter));
        }
        Ok(self)
    }

    /// Connect to an MCP server via HTTP and add its tools to the agent.
    pub async fn with_mcp_server_http(self, url: &str) -> Result<Self, McpError> {
        self.with_mcp_server_http_transport(HttpTransport::new(url)?)
            .await
    }

    /// Connect over a configured [`HttpTransport`] — one carrying an auth
    /// header ([`HttpTransport::with_header`]), say — and add the server's
    /// tools to the agent.
    pub async fn with_mcp_server_http_transport(
        mut self,
        transport: HttpTransport,
    ) -> Result<Self, McpError> {
        let client = McpClient::connect_http_with(transport).await?;
        let client = Arc::new(tokio::sync::Mutex::new(client));
        let adapters = McpToolAdapter::from_client(client).await?;
        for adapter in adapters {
            self.tools.push(Box::new(adapter));
        }
        Ok(self)
    }

    // -- State access --

    pub fn messages(&self) -> &[AgentMessage] {
        &self.messages
    }

    pub fn is_streaming(&self) -> bool {
        self.is_streaming
    }

    /// Replace the agent's tools. Like the other tool and history setters,
    /// this applies to the agent's state even while a run is out (started,
    /// not yet joined by `finish()` or the next run): the run hands its tools
    /// and history back when joined, and the change is applied on top of
    /// them then, in the order made. Until then [`messages`](Self::messages)
    /// shows the history as it was when the run started.
    pub fn set_tools(&mut self, tools: Vec<Box<dyn AgentTool>>) {
        self.edit(PendingEdit::Tools(tools));
    }

    /// Clear the history; during a run, as [`set_tools`](Self::set_tools)
    /// describes.
    pub fn clear_messages(&mut self) {
        self.edit(PendingEdit::Replace(Vec::new()));
    }

    /// Append a message; during a run it follows the run's output, as
    /// [`set_tools`](Self::set_tools) describes.
    pub fn append_message(&mut self, msg: AgentMessage) {
        self.edit(PendingEdit::Append(msg));
    }

    /// Replace the history. While a run is out this applies after the run
    /// is joined and replaces its output too — a copy of
    /// [`messages`](Self::messages) taken during the run is the history as
    /// it started — so use [`append_message`](Self::append_message), or
    /// `finish()` first.
    pub fn replace_messages(&mut self, msgs: Vec<AgentMessage>) {
        self.edit(PendingEdit::Replace(msgs));
    }

    /// The history as JSON. During a run (not yet joined) it is the history
    /// as the run started, without the run's output or changes made since:
    /// `finish()` first.
    pub fn save_messages(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.messages)
    }

    /// Replace the history from JSON. During a run, as
    /// [`replace_messages`](Self::replace_messages): it replaces the run's
    /// output too — `finish()` first.
    pub fn restore_messages(&mut self, json: &str) -> Result<(), serde_json::Error> {
        let msgs: Vec<AgentMessage> = serde_json::from_str(json)?;
        self.edit(PendingEdit::Replace(msgs));
        Ok(())
    }

    // -- Queue management --

    /// Queue a steering message (interrupts agent mid-tool-execution)
    pub fn steer(&self, msg: AgentMessage) {
        self.steering_queue.lock().unwrap().push(msg);
    }

    /// Queue a follow-up message (processed after agent finishes)
    pub fn follow_up(&self, msg: AgentMessage) {
        self.follow_up_queue.lock().unwrap().push(msg);
    }

    /// Queue multiple steering messages under a single lock acquisition.
    ///
    /// Use this to requeue messages from [`Agent::take_steering_queue`] — a
    /// per-message [`Agent::steer`] loop can be interleaved by the running
    /// loop's steering checks, splitting the batch across turns.
    pub fn steer_all(&self, msgs: Vec<AgentMessage>) {
        self.steering_queue.lock().unwrap().extend(msgs);
    }

    /// Queue multiple follow-up messages under a single lock acquisition.
    pub fn follow_up_all(&self, msgs: Vec<AgentMessage>) {
        self.follow_up_queue.lock().unwrap().extend(msgs);
    }

    pub fn clear_steering_queue(&self) {
        self.steering_queue.lock().unwrap().clear();
    }

    pub fn clear_follow_up_queue(&self) {
        self.follow_up_queue.lock().unwrap().clear();
    }

    pub fn clear_all_queues(&self) {
        self.clear_steering_queue();
        self.clear_follow_up_queue();
    }

    /// Snapshot of the messages currently waiting in the steering queue.
    ///
    /// The snapshot is a point-in-time copy for display purposes — the agent
    /// loop may drain the queue at any moment. For atomic remove-and-edit,
    /// use [`Agent::take_steering_queue`].
    pub fn steering_queue_snapshot(&self) -> Vec<AgentMessage> {
        self.steering_queue.lock().unwrap().clone()
    }

    /// Snapshot of the messages currently waiting in the follow-up queue.
    pub fn follow_up_queue_snapshot(&self) -> Vec<AgentMessage> {
        self.follow_up_queue.lock().unwrap().clone()
    }

    /// Number of messages currently waiting in the steering queue.
    pub fn steering_queue_len(&self) -> usize {
        self.steering_queue.lock().unwrap().len()
    }

    /// Number of messages currently waiting in the follow-up queue.
    pub fn follow_up_queue_len(&self) -> usize {
        self.follow_up_queue.lock().unwrap().len()
    }

    /// Atomically drain the steering queue and return its messages.
    ///
    /// Enables edit-and-requeue UIs: take the queue, let the user edit or
    /// drop entries, then push the survivors back with [`Agent::steer_all`].
    ///
    /// Only the drain itself is atomic. For edit-and-requeue flows:
    /// - Messages the running loop has already picked up (but not yet
    ///   injected into history) are no longer in the queue and cannot be
    ///   retracted here.
    /// - If the run finishes while the queue is taken, requeued messages
    ///   are delivered at the start of the *next* run.
    /// - After [`Agent::reset`], discard taken messages instead of
    ///   requeueing them — they belong to the discarded conversation.
    pub fn take_steering_queue(&self) -> Vec<AgentMessage> {
        std::mem::take(&mut *self.steering_queue.lock().unwrap())
    }

    /// Atomically drain the follow-up queue and return its messages.
    pub fn take_follow_up_queue(&self) -> Vec<AgentMessage> {
        std::mem::take(&mut *self.follow_up_queue.lock().unwrap())
    }

    pub fn set_steering_mode(&mut self, mode: QueueMode) {
        self.steering_mode = mode;
    }

    pub fn set_follow_up_mode(&mut self, mode: QueueMode) {
        self.follow_up_mode = mode;
    }

    // -- Control --

    pub fn abort(&self) {
        if let Some(ref cancel) = self.cancel {
            cancel.cancel();
        }
    }

    pub async fn reset(&mut self) {
        // Cancel cooperatively first, then await to recover tools
        if let Some(ref cancel) = self.cancel {
            cancel.cancel();
        }
        if let Some(run) = self.pending_completion.as_mut() {
            // Await the cancelled task to recover tools. Taken only once
            // joined, so a dropped `reset` loses nothing.
            let joined = (&mut run.handle).await;
            let run = self.pending_completion.take().expect("checked above");
            match joined {
                Ok((tools, _messages, _stats)) => self.tools = tools,
                Err(e) => tracing::error!("Agent loop task failed: {}", e),
            }
            // A tool change made during the run still applies; its history
            // changes go with the history.
            if let Some(tools) = run.edits.tools {
                self.tools = tools;
            }
        }
        self.messages.clear();
        self.spend = SessionStats::default();
        self.clear_all_queues();
        self.is_streaming = false;
        self.cancel = None;
    }

    // -- Prompting --

    /// Send a text prompt. Returns a receiver of AgentEvents immediately,
    /// with the agent loop running concurrently so events stream in real-time.
    ///
    /// Call [`finish()`](Self::finish) after draining the receiver to restore
    /// agent state (messages, tools). `finish()` is also called automatically
    /// at the start of the next `prompt` / `continue_loop` call.
    ///
    pub async fn prompt(&mut self, text: impl Into<String>) -> mpsc::UnboundedReceiver<AgentEvent> {
        let msg = AgentMessage::Llm(Message::user(text));
        self.prompt_messages(vec![msg]).await
    }

    /// Send a prompt and parse the reply into `T`, with the JSON Schema
    /// enforced natively by the provider (Anthropic: `output_config.format`
    /// when [`AnthropicCompat::native_structured_output`](crate::provider::AnthropicCompat::native_structured_output)
    /// is set, as in every `claude_*` preset, else a forced tool call;
    /// OpenAI-compatible: `json_schema` response format; Gemini:
    /// `responseSchema`; other providers log a warning and return free text,
    /// which still must parse into `T`).
    ///
    /// Runs the loop to completion internally (no event receiver). Derive the
    /// schema however you like — by hand or e.g. with the `schemars` crate.
    ///
    /// Note: on Anthropic's tool-forcing path the forced tool call preempts
    /// regular tools for that request — treat structured prompts there as
    /// extraction/finalization calls, not agentic tool-using turns.
    pub async fn prompt_structured<T: serde::de::DeserializeOwned>(
        &mut self,
        text: impl Into<String>,
        schema: serde_json::Value,
    ) -> Result<T, StructuredPromptError> {
        // The schema is threaded through this call's loop config only — it is
        // never stored on the agent, so a dropped/timed-out future cannot
        // leave the agent stuck in schema-forcing mode.
        let schema = crate::provider::OutputSchema::new("structured_output", schema);
        // An earlier run not yet joined (and its queued changes) would move
        // the history after this point: join it first, so the scan below
        // sees only this call's messages.
        self.finish().await;
        let history_len = self.messages.len();

        let msg = AgentMessage::Llm(Message::user(text));
        let mut rx = self.prompt_messages_internal(vec![msg], Some(schema)).await;
        while rx.recv().await.is_some() {}
        self.finish().await;

        // Only messages produced by THIS run count — never parse stale text
        // from earlier turns. (Compaction can shrink history below
        // history_len; saturating slice keeps the scan sound.)
        let run_messages = self.messages.get(history_len.min(self.messages.len())..);
        let last_assistant = run_messages
            .into_iter()
            .flatten()
            .rev()
            .find_map(|m| match m {
                AgentMessage::Llm(Message::Assistant {
                    content,
                    stop_reason,
                    error_message,
                    ..
                }) => Some((content, stop_reason, error_message)),
                _ => None,
            });

        let Some((content, stop_reason, error_message)) = last_assistant else {
            return Err(StructuredPromptError::NoOutput);
        };

        // A failed provider call is not a parse problem — surface it as such.
        // A cancelled call (`Aborted`) carries the provider's "Cancelled".
        if *stop_reason == StopReason::Error || *stop_reason == StopReason::Aborted {
            return Err(StructuredPromptError::Provider {
                message: error_message
                    .clone()
                    .unwrap_or_else(|| "provider error (no detail)".into()),
            });
        }
        // A refusal is not output: its text is the model's explanation, never
        // the requested JSON, and a content-filtered reply may be cut short.
        // Reported with the explanation, rather than as a Parse failure over
        // the refusal text or as NoOutput when the filter left nothing.
        if *stop_reason == StopReason::Refusal {
            return Err(StructuredPromptError::Provider {
                message: error_message
                    .clone()
                    .unwrap_or_else(|| "response stopped as a refusal (no detail)".into()),
            });
        }

        // The structured payload is the LAST text block: tool-forcing unwrap
        // appends it after any preamble text the model produced.
        let raw = content
            .iter()
            .rev()
            .find_map(|c| match c {
                Content::Text { text } if !text.is_empty() => Some(text.clone()),
                _ => None,
            })
            .ok_or(StructuredPromptError::NoOutput)?;

        // Defensive: some models wrap JSON in markdown fences.
        let cleaned = raw
            .trim()
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim();
        serde_json::from_str(cleaned).map_err(|source| StructuredPromptError::Parse {
            source,
            raw: raw.clone(),
        })
    }

    /// Send messages as a prompt. Returns a receiver immediately with the
    /// agent loop running concurrently for true streaming.
    ///
    /// Call [`finish()`](Self::finish) after draining events to restore state.
    ///
    pub async fn prompt_messages(
        &mut self,
        messages: Vec<AgentMessage>,
    ) -> mpsc::UnboundedReceiver<AgentEvent> {
        self.prompt_messages_internal(messages, None).await
    }

    /// Shared plumbing for `prompt_messages` and `prompt_structured`. The
    /// structured-output schema is per-call state: it lives on this run's
    /// `AgentLoopConfig` only, never on the agent.
    async fn prompt_messages_internal(
        &mut self,
        messages: Vec<AgentMessage>,
        output_schema: Option<crate::provider::OutputSchema>,
    ) -> mpsc::UnboundedReceiver<AgentEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.start_run(RunInput::Prompt(messages), output_schema, tx)
            .await;
        rx
    }

    /// The one run starter behind every `prompt*` / `continue_loop*` method:
    /// joins the previous run, resolves this run's sourced tools, then spawns
    /// the loop with this agent's state, which [`finish`](Self::finish)
    /// takes back.
    async fn start_run(
        &mut self,
        input: RunInput,
        output_schema: Option<crate::provider::OutputSchema>,
        tx: mpsc::UnboundedSender<AgentEvent>,
    ) {
        self.finish().await; // restore from previous if needed
                             // Every run is spawned and joined by `finish`, so nothing can leave
                             // the agent streaming without a run to join.
        debug_assert!(
            !self.is_streaming,
            "a run is streaming with nothing to join"
        );
        if matches!(input, RunInput::Continue) {
            assert!(!self.messages.is_empty(), "No messages to continue from.");
        }

        // Resolve this run's sourced tools before touching any state.
        let mut sourced = self.collect_sourced_tools().await;

        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        self.is_streaming = true;

        let (tools, own_tools) = self.take_tools(&mut sourced);
        let mut context = AgentContext {
            system_prompt: self.system_prompt.clone(),
            messages: self.messages.clone(),
            tools,
        };

        let mut config = self.build_config();
        config.output_schema = output_schema;
        // Asked again between turns when a source's generation moves.
        *config.sourced.get_mut().unwrap_or_else(|p| p.into_inner()) = Some(sourced);

        // The run's spans stay children of the caller's span, and go to the
        // caller's subscriber: a scoped one (`tracing::subscriber::with_default`)
        // is thread-local, so a task that moves to another worker thread
        // would otherwise log to the global default.
        use tracing::instrument::WithSubscriber;
        let handle = crate::rt::spawn(
            tracing::Instrument::in_current_span(async move {
                let (_new_messages, stats) = match input {
                    RunInput::Prompt(messages) => {
                        agent_loop_with_stats(messages, &mut context, &config, tx, cancel).await
                    }
                    RunInput::Continue => {
                        agent_loop_continue_with_stats(&mut context, &config, tx, cancel).await
                    }
                };
                // Sourced tools belong to this run only.
                context.tools.truncate(own_tools);
                (context.tools, context.messages, stats)
            })
            .with_current_subscriber(),
        );

        self.pending_completion = Some(PendingRun {
            handle,
            edits: Edits::default(),
        });
    }

    /// Wait for the run just started, for the `*_with_sender` methods. If
    /// this future is dropped first (a timeout, a `select!`), the run is
    /// cancelled: it ends as aborted, its events still reach the sender, and
    /// the next [`finish`](Self::finish) or prompt takes the agent's state
    /// back.
    ///
    /// A panic in the run reaches the caller, as it did when these methods
    /// ran the loop inline.
    async fn join_run(&mut self) {
        let stop_if_dropped = self.cancel.clone().map(CancellationToken::drop_guard);
        let failed = self.join_pending().await;
        if let Some(guard) = stop_if_dropped {
            guard.disarm();
        }
        if let Some(e) = failed {
            #[cfg(not(target_arch = "wasm32"))]
            if e.is_panic() {
                std::panic::resume_unwind(e.into_panic());
            }
            tracing::error!("Agent loop task failed: {}", e);
        }
    }

    /// Send a text prompt, streaming events to a caller-provided sender.
    ///
    /// The caller provides an external sender and sets up a consumer task
    /// before calling this method. This method returns once the loop has
    /// finished and state is restored — unlike [`prompt()`](Self::prompt),
    /// which returns the receiver immediately. The loop runs on its own task
    /// either way.
    ///
    /// **Dropping this future stops the run** (wrap it in
    /// `tokio::time::timeout` to bound it): the run is cancelled and ends as
    /// aborted, and the next [`finish`](Self::finish) or prompt restores the
    /// agent's messages and tools. Its last events (including
    /// [`AgentEvent::AgentEnd`]) still reach `tx` as long as the `Agent`
    /// lives until the run has ended: call `finish()` after the timeout
    /// rather than dropping the agent, whose `Drop` aborts the run.
    ///
    /// A panic in the run that the loop doesn't contain (tools, middleware,
    /// extensions and tool sources are contained; a provider or a lifecycle
    /// callback is not) propagates out of this method. The agent's tools are
    /// lost with the run, as they would be after a panic in
    /// [`prompt()`](Self::prompt).
    ///
    /// To steer or abort a run while it is going, use
    /// [`prompt()`](Self::prompt), which leaves the agent free.
    ///
    /// ```rust,no_run
    /// # use yoagent::Agent;
    /// # use yoagent::provider::{MockProvider, ModelConfig};
    /// # async fn example() {
    /// let mut agent = Agent::from_provider(MockProvider::text("hi"), ModelConfig::mock());
    /// let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    /// tokio::spawn(async move {
    ///     while let Some(event) = rx.recv().await { /* real-time */ }
    /// });
    /// agent.prompt_with_sender("hello", tx).await;
    /// # }
    /// ```
    ///
    pub async fn prompt_with_sender(
        &mut self,
        text: impl Into<String>,
        tx: mpsc::UnboundedSender<AgentEvent>,
    ) {
        let msg = AgentMessage::Llm(Message::user(text));
        self.prompt_messages_with_sender(vec![msg], tx).await;
    }

    /// Send messages as a prompt, streaming events to a caller-provided sender.
    /// Returns once the loop has finished and state is restored; dropping the
    /// future stops the run (see [`prompt_with_sender`](Self::prompt_with_sender)).
    ///
    pub async fn prompt_messages_with_sender(
        &mut self,
        messages: Vec<AgentMessage>,
        tx: mpsc::UnboundedSender<AgentEvent>,
    ) {
        self.start_run(RunInput::Prompt(messages), None, tx).await;
        self.join_run().await;
    }

    /// Continue from current context (for retries after errors). Returns a
    /// receiver immediately with the loop running concurrently.
    ///
    /// A history ending in tool calls with no results (a response that ended
    /// in an error or a cancel, a run killed while its tools ran, a session
    /// saved mid-turn) is continued from those calls answered with an error
    /// result: "not run", or "no result was recorded … check before calling
    /// it again". They are not run again. Every run that sends a request,
    /// prompted or continued, answers such calls first, since every provider
    /// refuses a request with one.
    ///
    /// Call [`finish()`](Self::finish) after draining events to restore state.
    ///
    /// # Panics
    ///
    /// Panics if there are no messages to continue from, or if the history
    /// ends with an assistant answer that has no tool calls (even an errored
    /// one): there is nothing to continue from; prompt instead.
    pub async fn continue_loop(&mut self) -> mpsc::UnboundedReceiver<AgentEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.start_run(RunInput::Continue, None, tx).await;
        rx
    }

    /// Continue from current context, streaming events to a caller-provided sender.
    /// Returns once the loop has finished and state is restored; dropping the
    /// future stops the run (see [`prompt_with_sender`](Self::prompt_with_sender)).
    ///
    /// # Panics
    ///
    /// Panics if there are no messages to continue from.
    pub async fn continue_loop_with_sender(&mut self, tx: mpsc::UnboundedSender<AgentEvent>) {
        self.start_run(RunInput::Continue, None, tx).await;
        self.join_run().await;
    }

    /// Wait for the running agent loop to finish and restore state
    /// (messages, tools, streaming flag).
    ///
    /// Called automatically at the start of all prompting methods
    /// ([`prompt()`](Self::prompt), [`prompt_messages()`](Self::prompt_messages),
    /// [`prompt_messages_with_sender()`](Self::prompt_messages_with_sender),
    /// [`continue_loop()`](Self::continue_loop),
    /// [`continue_loop_with_sender()`](Self::continue_loop_with_sender)).
    /// Call explicitly when you need to access [`messages()`](Self::messages)
    /// right after draining events.
    ///
    /// Safe to cancel: if this future is dropped before the run ends, the run
    /// stays pending and the next `finish` (or prompt) joins it.
    pub async fn finish(&mut self) {
        if let Some(e) = self.join_pending().await {
            tracing::error!("Agent loop task failed: {}", e);
        }
    }

    /// Join the pending run, if any, and take its state back. Returns the
    /// task's error when it panicked or was aborted; the agent's tools went
    /// with it, so it then has none unless a `set_tools` was made during the
    /// run.
    async fn join_pending(&mut self) -> Option<crate::rt::JoinError> {
        // Await the handle in place and take it only once the run has ended,
        // so dropping this future mid-wait doesn't lose the run (and with it
        // the agent's tools and history).
        let run = self.pending_completion.as_mut()?;
        let joined = (&mut run.handle).await;
        self.take_back(joined)
    }

    /// Take a joined run's state back: its tools, history and spend.
    fn take_back(
        &mut self,
        joined: Result<RunReturn, crate::rt::JoinError>,
    ) -> Option<crate::rt::JoinError> {
        let edits = self
            .pending_completion
            .take()
            .map(|run| run.edits)
            .unwrap_or_default();
        self.is_streaming = false;
        self.cancel = None;
        let failed = match joined {
            Ok((tools, messages, stats)) => {
                self.tools = tools;
                self.messages = messages;
                self.spend.merge(&stats);
                None
            }
            Err(e) => Some(e),
        };
        if let Some(tools) = edits.tools {
            self.tools = tools;
        }
        if let Some(history) = edits.history {
            self.messages = history;
        }
        self.messages.extend(edits.appended);
        failed
    }

    /// Apply `edit` now, or — while a run is out — when that run is joined.
    /// A run whose task has already ended is taken back first, without
    /// waiting, so the change shows at once.
    fn edit(&mut self, edit: PendingEdit) {
        if let Some(run) = self.pending_completion.as_mut() {
            match futures::FutureExt::now_or_never(&mut run.handle) {
                Some(joined) => {
                    if let Some(e) = self.take_back(joined) {
                        tracing::error!("Agent loop task failed: {}", e);
                    }
                }
                None => {
                    run.edits.add(edit);
                    return;
                }
            }
        }
        match edit {
            PendingEdit::Tools(tools) => self.tools = tools,
            PendingEdit::Append(msg) => self.messages.push(msg),
            PendingEdit::Replace(msgs) => self.messages = msgs,
        }
    }

    // -- Internal --

    /// The explicit key if set, else the provider-conventional env var
    /// (see [`crate::provider::resolve_api_key`]).
    fn resolved_api_key(&self) -> String {
        if !self.api_key.is_empty() {
            return self.api_key.clone();
        }
        crate::provider::resolve_api_key_or_warn(self.model_config.as_ref())
    }

    /// Total dollar cost of the assistant turns currently in history, using
    /// the model's [`CostConfig`](crate::provider::CostConfig) rates.
    ///
    /// Returns `None` when no `ModelConfig` is set or when the config is
    /// unpriced (`cost: None` — see
    /// [`ModelConfig::cost`](crate::provider::ModelConfig::cost)), so `None`
    /// means "can't price this", never "free". A free model (`Some` with zero
    /// rates) returns `Some(0.0)`. Rates come from the
    /// *current* model config; sessions that switched models mid-way are
    /// priced entirely at the current rates.
    ///
    /// **History-derived**: this prices whatever the message history holds,
    /// so it follows the history — [`clear_messages`](Self::clear_messages),
    /// [`replace_messages`](Self::replace_messages) and compaction lower it,
    /// and history loaded with [`with_messages`](Self::with_messages) or
    /// [`restore_messages`](Self::restore_messages) raises it. It is "what
    /// the current context cost", not "what this agent spent", and it
    /// excludes sub-agents. For the bill, use
    /// [`total_cost_usd`](Self::total_cost_usd).
    pub fn session_cost_usd(&self) -> Option<f64> {
        let cost = self.model_config.as_ref()?.cost.as_ref()?;
        Some(
            self.messages
                .iter()
                .filter_map(|m| match m {
                    AgentMessage::Llm(Message::Assistant { usage, .. }) => {
                        Some(cost.cost_usd(usage))
                    }
                    _ => None,
                })
                .sum(),
        )
    }

    /// What [`SubAgentTool`](crate::SubAgentTool)s spent on this agent's
    /// behalf, over every run since construction or the last
    /// [`reset`](Self::reset) — nested sub-agents included, each priced at its
    /// own model's rates.
    ///
    /// Only the delegated part. For the whole bill use
    /// [`total_cost_usd`](Self::total_cost_usd) /
    /// [`total_usage`](Self::total_usage), which cover the same window; do not
    /// add this to [`session_cost_usd`](Self::session_cost_usd) — that is
    /// history-derived and so covers a different window, and adding two
    /// `Option<f64>`s by hand gets the unpriced case wrong.
    ///
    /// **Window: runs, not history.** Sub-agent spend is not recorded in
    /// message history, so [`clear_messages`](Self::clear_messages),
    /// [`replace_messages`](Self::replace_messages) and compaction leave it
    /// untouched; only [`reset`](Self::reset) zeroes it.
    ///
    /// A run started by [`prompt`](Self::prompt) or
    /// [`continue_loop`](Self::continue_loop) is counted once it is joined by
    /// [`finish`](Self::finish) (or the next prompt). Per run, the same figure
    /// is on [`AgentEvent::AgentEnd`] as `stats.sub_agents`.
    pub fn sub_agent_spend(&self) -> &SubAgentSpend {
        &self.spend.sub_agents
    }

    /// What compaction's summarization requests
    /// ([`LlmCompaction`](crate::LlmCompaction)) cost over every run since
    /// construction or the last [`reset`](Self::reset) — sub-agents'
    /// compaction included, each request priced at its summarization model's
    /// rates. Per run, the same figure is on [`AgentEvent::AgentEnd`] as
    /// `stats.compaction`; see [`SessionStats::compaction`] for when a
    /// background request is counted.
    ///
    /// Only the compaction part, already included in
    /// [`total_cost_usd`](Self::total_cost_usd) /
    /// [`total_usage`](Self::total_usage), which cover the same window.
    ///
    /// A summary request is counted by the run that drains it, so one that
    /// finishes after the last run (or is in flight at [`reset`](Self::reset))
    /// lands in the next run's figures, after a reset.
    pub fn compaction_spend(&self) -> &CompactionSpend {
        &self.spend.compaction
    }

    /// What extensions recorded through a
    /// [`SpendHandle`](crate::extension::SpendHandle) — model calls made
    /// outside the runs' own turns — over every run since construction or the
    /// last [`reset`](Self::reset), sub-agents' included, each call priced at
    /// its own model's rates. Per run, the same figure is on
    /// [`AgentEvent::AgentEnd`] as `stats.extensions`.
    ///
    /// Only the extension part, already included in
    /// [`total_cost_usd`](Self::total_cost_usd) /
    /// [`total_usage`](Self::total_usage), which cover the same window.
    pub fn extension_spend(&self) -> &crate::types::ExtensionSpend {
        &self.spend.extensions
    }

    /// Everything this agent's runs spent in dollars — its own turns plus
    /// every sub-agent they delegated to, each run priced at its own model's
    /// rates at the time it ran, plus compaction's summarization requests
    /// ([`compaction_spend`](Self::compaction_spend)) and decision-model
    /// requests ([`SessionStats::decision`]).
    ///
    /// **Window: the same as [`sub_agent_spend`](Self::sub_agent_spend)** —
    /// every run since construction or the last [`reset`](Self::reset),
    /// accumulated from each run's [`SessionStats`] (the figures on
    /// [`AgentEvent::AgentEnd`]). Money spent stays spent:
    /// [`clear_messages`](Self::clear_messages),
    /// [`replace_messages`](Self::replace_messages) and compaction do not
    /// lower it, and history loaded with [`with_messages`](Self::with_messages)
    /// or [`restore_messages`](Self::restore_messages) — spent by some earlier
    /// agent — does not raise it. That is where it differs from
    /// [`session_cost_usd`](Self::session_cost_usd), which prices the
    /// current history.
    ///
    /// `None` when any part of the spend cannot be priced (see
    /// [`SubAgentSpend::is_unpriced`] / [`SessionStats::is_unpriced`]) — an
    /// unpriced sub-agent makes the bill unknown, not silently low — and when
    /// no run has carried a cost yet (nothing spent, nothing priced). A priced
    /// turn that reported no usage makes it `Some(0.0)`. With no delegation,
    /// summarizing compaction or decision model it is this agent's own cost.
    pub fn total_cost_usd(&self) -> Option<f64> {
        self.spend.total_cost_usd()
    }

    /// Provider usage of everything this agent's runs spent — its own turns
    /// plus every sub-agent's, plus compaction's summarization requests
    /// (decision-model tokens are not included). Same window as
    /// [`total_cost_usd`](Self::total_cost_usd). `total_tokens` stays 0, as in
    /// [`SessionStats::usage`].
    pub fn total_usage(&self) -> Usage {
        self.spend.total_usage()
    }

    fn build_config(&self) -> AgentLoopConfig {
        if self.thinking_level != ThinkingLevel::Off {
            if let Some(mc) = &self.model_config {
                if !mc.reasoning {
                    tracing::warn!(
                        "thinking_level is set but model '{}' is not marked \
                         reasoning-capable (ModelConfig.reasoning = false)",
                        mc.id
                    );
                }
            }
        }
        let steering_queue = self.steering_queue.clone();
        let steering_mode = self.steering_mode;

        let follow_up_queue = self.follow_up_queue.clone();
        let follow_up_mode = self.follow_up_mode;

        // The decision integration (advisor, tool gate) runs as extensions,
        // appended after the agent's own below.
        #[cfg(feature = "decision")]
        let decision_extensions = crate::decision::wire(
            self.decision.as_ref(),
            self.tool_gate.as_ref(),
            &self.skills,
        );
        let (turn_hooks, tool_middleware) = (self.turn_hooks.clone(), self.tool_middleware.clone());
        let provider: Arc<dyn StreamProvider> = if turn_hooks.is_empty() {
            self.provider.clone()
        } else {
            Arc::new(crate::provider::TurnHookProvider::new(
                self.provider.clone(),
                turn_hooks,
            ))
        };

        let mut config = AgentLoopConfig::new(provider, self.model.clone());
        config.api_key = self.resolved_api_key();
        config.thinking_level = self.thinking_level;
        config.max_tokens = self.max_tokens;
        config.temperature = self.temperature;
        config.model_config = self.model_config.clone();
        config.get_steering_messages = Some(Box::new(move || {
            let mut queue = steering_queue.lock().unwrap();
            match steering_mode {
                QueueMode::OneAtATime => {
                    if queue.is_empty() {
                        vec![]
                    } else {
                        vec![queue.remove(0)]
                    }
                }
                QueueMode::All => queue.drain(..).collect(),
            }
        }));
        config.context_config = if self.context_management_disabled {
            None
        } else {
            Some(self.context_config.clone().unwrap_or_else(|| {
                self.model_config
                    .as_ref()
                    .map(|m| ContextConfig::from_context_window(m.context_window))
                    .unwrap_or_default()
            }))
        };
        config.compaction_strategy = self.compaction_strategy.clone();
        config.execution_limits = self.execution_limits.clone();
        config.cache_config = self.cache_config.clone();
        config.tool_output_sink = self.shared_state.clone();
        config.tool_execution = self.tool_execution.clone();
        config.retry_config = self.retry_config.clone();
        config.max_retry_after = self.max_retry_after;
        config.rate_limit_window = self.rate_limit_window;
        config.get_follow_up_messages = Some(Box::new(move || {
            let mut queue = follow_up_queue.lock().unwrap();
            match follow_up_mode {
                QueueMode::OneAtATime => {
                    if queue.is_empty() {
                        vec![]
                    } else {
                        vec![queue.remove(0)]
                    }
                }
                QueueMode::All => queue.drain(..).collect(),
            }
        }));
        config.before_turn = self.before_turn.clone();
        config.after_turn = self.after_turn.clone();
        config.on_error = self.on_error.clone();
        config.input_filters = self.input_filters.clone();
        config.tool_middleware = tool_middleware;
        config.extensions = self.extensions.clone();
        // The decision features (advisor, gate) run after the agent's own
        // extensions, so the gate judges the final call.
        #[cfg(feature = "decision")]
        config.extensions.extend(decision_extensions);
        config.tree_extensions = self.tree_extensions.clone();
        config.max_stop_continues = self.max_stop_continues;
        config.run_label = self.run_label.clone();
        config.inherited_extensions = self.inherited_extensions.clone();
        config.depth = self.depth;
        config.delegated_by = self.delegated_by.clone();
        config.parent_run_id = self.parent_run_id.clone();
        config
    }
}

/// Cancel and abort any in-flight agent loop when the `Agent` goes away.
///
/// [`JoinHandle`] does not cancel its task on drop, so without this a dropped
/// streaming `Agent` leaves the spawned loop running as an orphan — burning
/// tokens on work nobody will read, holding the tools, and keeping the event
/// channel alive so the caller's receiver never closes.
///
/// Every run is spawned, so this covers runs started by any `prompt*` /
/// `continue_loop*` method that have not been joined yet.
///
/// **A dropped `Agent` kills its run.** Keep the `Agent` alive until you have
/// drained the receiver; dropping it early closes the channel *without* an
/// [`AgentEvent::AgentEnd`], which a consumer looping on `recv()` cannot
/// distinguish from a clean finish.
///
/// Three limitations, inherent to `Drop` rather than oversights:
///
/// - **Tools are dropped, not recovered.** `Drop` cannot await the task to take
///   them back. [`reset`](Agent::reset) cancels then awaits (but also clears
///   messages and every queue); [`finish`](Agent::finish) awaits natural
///   completion without cancelling, so it blocks until the run ends.
/// - **In-flight tool side effects may be half-applied** — a partly written
///   file, an open transaction. Nothing is rolled back.
/// - **A tool blocked in synchronous code keeps running.** Abort only takes
///   effect at an await point. `tokio::task::spawn_blocking` makes the *loop*
///   promptly abortable but does not stop the blocking closure itself; for
///   genuinely interruptible work, have the tool poll the cancellation token it
///   receives on [`ToolContext`].
impl Drop for Agent {
    fn drop(&mut self) {
        // Cancel first so the child tokens handed to tools via ToolContext, and
        // any sub-agent tasks spawned beneath them, observe the shutdown — those
        // outlive the abort below. The loop task itself is stopped by abort(),
        // which drops it at its next poll rather than polling it again.
        if let Some(ref cancel) = self.cancel {
            cancel.cancel();
        }
        if let Some(PendingRun { handle, .. }) = self.pending_completion.take() {
            if self.is_streaming && !handle.is_finished() {
                tracing::warn!(
                    "Agent dropped mid-run; aborting the loop. The event receiver will \
                     close without an AgentEnd event and in-flight tool side effects may \
                     be partially applied. Call finish() or reset() to end a run cleanly."
                );
            }
            handle.abort();
        }
    }
}

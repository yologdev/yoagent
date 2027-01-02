# The Agent Loop

The agent loop is the core of yoagent. It implements the fundamental cycle:

```
User prompt → LLM call → Tool execution → LLM call → ... → Final response
```

## How It Works

```
┌──────────────────────────────────────────────┐
│                  agent_loop()                │
│                                              │
│  1. Add prompts to context                   │
│  2. Emit AgentStart + TurnStart              │
│                                              │
│  ┌─────────── Inner Loop ──────────────┐     │
│  │  • Check steering messages          │     │
│  │  • Check execution limits           │     │
│  │  • Compact context (if configured)  │     │
│  │  • Stream LLM response (with retry) │     │
│  │  • Extract tool calls               │     │
│  │  • Execute tools (with steering)    │     │
│  │  • Emit TurnEnd                     │     │
│  │  • Continue if tool_calls or steer  │     │
│  └─────────────────────────────────────┘     │
│                                              │
│  3. Check follow-up messages                 │
│  4. If follow-ups exist, loop again          │
│  5. Emit AgentEnd                            │
└──────────────────────────────────────────────┘
```

## Entry Points

### `agent_loop()`

Starts a new agent run with prompt messages:

```rust
pub async fn agent_loop(
    prompts: Vec<AgentMessage>,
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    tx: mpsc::UnboundedSender<AgentEvent>,
    cancel: CancellationToken,
) -> Vec<AgentMessage>
```

The prompts are added to context, then the loop runs. Returns all new messages generated during the run.

### `agent_loop_continue()`

Resumes from existing context (e.g., after an error or retry):

```rust
pub async fn agent_loop_continue(
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    tx: mpsc::UnboundedSender<AgentEvent>,
    cancel: CancellationToken,
) -> Vec<AgentMessage>
```

Tool calls left without a result (a run killed mid-tools, a session saved mid-turn) are answered first with an error result — they are never run again — so a history ending in an assistant message with open tool calls can be continued. It panics if the context is empty, or if it then still ends with an assistant message (one with no open tool calls): there is nothing to continue from.

## AgentLoopConfig

Build it with `AgentLoopConfig::new(provider, model)`, which sets every other field to its default, then set the fields you need. The struct is `#[non_exhaustive]`: it cannot be built as a struct literal outside the crate, so new fields can be added without breaking callers.

```rust
#[non_exhaustive]
pub struct AgentLoopConfig {
    pub provider: Arc<dyn StreamProvider>,
    pub model: String,
    pub api_key: String,
    pub thinking_level: ThinkingLevel,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub model_config: Option<ModelConfig>,
    pub convert_to_llm: Option<ConvertToLlmFn>,
    pub transform_context: Option<TransformContextFn>,
    pub get_steering_messages: Option<GetMessagesFn>,
    pub get_follow_up_messages: Option<GetMessagesFn>,
    pub context_config: Option<ContextConfig>,
    pub compaction_strategy: Option<Arc<dyn CompactionStrategy>>,
    pub execution_limits: Option<ExecutionLimits>,
    pub cache_config: CacheConfig,
    pub tool_output_sink: Option<SharedState>,
    pub tool_execution: ToolExecutionStrategy,
    pub tool_middleware: Vec<Arc<dyn ToolMiddleware>>,
    pub output_schema: Option<OutputSchema>,
    pub retry_config: RetryConfig,
    pub max_retry_after: Option<Duration>,
    pub rate_limit_window: Option<Duration>,
    pub before_turn: Option<BeforeTurnFn>,
    pub after_turn: Option<AfterTurnFn>,
    pub on_error: Option<OnErrorFn>,
    pub input_filters: Vec<Arc<dyn InputFilter>>,
    pub turn_delay: Option<Duration>,
    pub extensions: Vec<Arc<dyn Extension>>,
    pub tree_extensions: Vec<Arc<dyn Extension>>,
    pub max_stop_continues: usize,
    pub run_label: Option<String>,
}
```

| Field | Purpose |
|-------|---------|
| `provider` | The `StreamProvider` implementation to use |
| `model` | Model identifier (e.g., `"claude-sonnet-5"`) |
| `api_key` | API key for the provider |
| `thinking_level` | `Off`, `Minimal`, `Low`, `Medium`, `High`, `XHigh`, `Max` |
| `max_tokens` | Output token cap per request; `None`: OpenAI-compatible sends the `model_config`'s `max_tokens`; Anthropic too, or 8,192 without a `model_config` (more when a thinking budget needs it); the other providers send no cap (the API's default) |
| `temperature` | Sampling temperature; `None` = not sent |
| `model_config` | Optional `ModelConfig` for multi-provider support (base URL, headers, compat flags) |
| `convert_to_llm` | Custom `AgentMessage[] → Message[]` conversion |
| `transform_context` | Pre-processing hook for context pruning |
| `get_steering_messages` | Returns user interruptions during tool execution |
| `get_follow_up_messages` | Returns queued work after agent would stop |
| `context_config` | Token budget and compaction settings. `None` (the default of `AgentLoopConfig::new`) means no compaction. `Agent` fills it in when not set: 80% of `model_config.context_window`, unless `without_context_management()` was called |
| `execution_limits` | Max turns, tokens, duration |
| `cache_config` | Prompt caching behavior (see [Prompt Caching](prompt-caching.md)) |
| `tool_output_sink` | `SharedState` that receives the full text of tool output truncated on append (see [Retrievable tool output](context-management.md#retrievable-tool-output)) |
| `tool_execution` | Parallel, Sequential, or Batched (see [Tools](tools.md#execution-strategies)) |
| `tool_middleware` | Approve/deny/modify chain run before every tool call (see [Tool Middleware](tools.md#permissions-tool-middleware)) |
| `output_schema` | JSON schema for a structured reply; `Agent::prompt_structured` sets it per call (see [Structured Outputs](structured-outputs.md)) |
| `retry_config` | Retry behavior for transient errors (see [Retry](retry.md)) |
| `max_retry_after` | Opt-in: the longest wait a server may ask for before a retry; a longer one ends the turn as an error at once (see [Rate limit headers](retry.md#rate-limit-headers)) |
| `rate_limit_window` | Opt-in: a time budget per turn for rate limits, separate from `retry_config.max_retries` (see [A separate budget for rate limits](retry.md#a-separate-budget-for-rate-limits)) |
| `before_turn` | Called before each LLM call; return `false` to abort (see [Callbacks](callbacks.md)) |
| `after_turn` | Called after each turn with messages and usage (see [Callbacks](callbacks.md)) |
| `on_error` | Called when a turn ends with `StopReason::Error`, with the error string; not on cancellation (`Aborted`) or for retried attempts (see [Callbacks](callbacks.md)) |
| `input_filters` | Input filters applied to user messages before the LLM call (see [Input Filters](callbacks.md#input-filters), [Async Input Filters](callbacks.md#async-input-filters)) |
| `compaction_strategy` | Custom compaction strategy (see [Custom Compaction](#custom-compaction) below) |
| `turn_delay` | Optional inter-turn delay to throttle API calls. Skips the first turn. Useful for rate-limit-sensitive providers (e.g., OAuth tokens with low RPM caps) |
| `extensions` | Extensions for this run, dispatched after `tree_extensions` (see [Extensions](extensions.md)) |
| `tree_extensions` | Extensions for this run and every run it delegates to, at any depth; they run ahead of this agent's ordinary extensions (after any inherited from a parent run) |
| `max_stop_continues` | How many times per run an extension's `on_stop` may continue it (default 3) |
| `run_label` | The host's label for the run, passed to extensions as `RunContext::label` |

## Steering & Follow-Ups

### Steering

**Steering messages** interrupt the agent between tool executions. When they are checked depends on the [execution strategy](tools.md#execution-strategies): after each tool under `Sequential`, between batches under `Batched`, and only after every call has finished under the default `Parallel` (so nothing is skipped there). If a steering message is found at a check:

1. The tools already running finish normally
2. Tool calls not started yet are **skipped** with `is_error: true` and "Skipped due to queued user message"
3. The steering message is injected into context
4. The loop continues with a new LLM call that sees the interruption

```rust
// While agent is running tools, redirect it:
agent.steer(AgentMessage::Llm(Message::user("Stop that. Instead, explain what you found.")));
```

### Follow-Ups

**Follow-up messages** are checked after the agent would normally stop (no more tool calls, no steering). If follow-ups exist, the loop continues with them as new input — the agent doesn't need to be re-prompted.

```rust
// Queue work for after the agent finishes its current task:
agent.follow_up(AgentMessage::Llm(Message::user("Now run the tests.")));
agent.follow_up(AgentMessage::Llm(Message::user("Then commit the changes.")));
```

### Queue Modes

Both queues support two delivery modes:

| Mode | Behavior |
|------|----------|
| `QueueMode::OneAtATime` | Delivers one message per turn (default) |
| `QueueMode::All` | Delivers all queued messages at once |

```rust
agent.set_steering_mode(QueueMode::All);
agent.set_follow_up_mode(QueueMode::OneAtATime);
```

### Queue Management

```rust
agent.clear_steering_queue();   // Drop all pending steers
agent.clear_follow_up_queue();  // Drop all pending follow-ups
agent.clear_all_queues();       // Drop everything
```

Clients that render the queue (e.g. showing pending messages while the agent
is busy) can inspect it without consuming:

```rust
let pending = agent.steering_queue_snapshot();  // point-in-time copy
let count = pending.len();
```

Use `steering_queue_len()` instead when only the count is needed — it avoids
cloning message contents, which matters for high-frequency polling.

For an edit-and-requeue UI, drain atomically and requeue the survivors as a
single batch:

```rust
let mut queued = agent.take_steering_queue(); // atomic drain
queued.pop();                                 // e.g. drop the newest entry
agent.steer_all(queued);                      // requeue the rest under one lock
```

These accessors pair with the spawn-based flows (`prompt()`,
`prompt_messages()`, `continue_loop()`). The `_with_sender` variants borrow
the agent mutably for the whole run, so the queue cannot be touched while one
is in flight. Dropping a `_with_sender` future (a `timeout`, a `select!`)
cancels the run: it ends aborted, its last events still reach the sender while
the `Agent` lives, and the next `finish()` or prompt restores the agent's
messages and tools.

Only the drain is atomic — the edit round trip is not:

- The loop keeps running while the queue is taken. If the run finishes
  during the edit, requeued survivors are delivered at the start of the
  *next* run.
- A message the loop has already picked up for injection is no longer in
  the queue: snapshots won't show it and `take_steering_queue()` cannot
  retract it.
- Messages steered concurrently during the edit window land ahead of
  requeued survivors (`steer` appends to the back; delivery pops the front).
- Delivery of a requeued batch follows the steering `QueueMode`: `All`
  injects it at one check, the default `OneAtATime` delivers one message
  per check.
- After `reset()`, discard taken messages instead of requeueing them.
- Pending queue contents are not included in `save_messages()` persistence —
  snapshot and store them separately if they must survive a restart.

### Low-Level API

When using `agent_loop()` directly, steering and follow-ups are provided via callback functions:

```rust
let mut config = AgentLoopConfig::new(provider, "model");
config.get_steering_messages = Some(Box::new(|| {
    // Return Vec<AgentMessage> — checked between tool calls
    vec![]
}));
config.get_follow_up_messages = Some(Box::new(|| {
    // Return Vec<AgentMessage> — checked when agent would stop
    vec![]
}));
```

## Custom Compaction

By default, when context exceeds the token budget in `ContextConfig`, yoagent runs a 3-level compaction strategy: truncate tool outputs → summarize old turns → drop middle messages. You can replace this with your own `CompactionStrategy`:

```rust
use yoagent::context::{CompactionStrategy, ContextConfig, compact_messages};
use yoagent::types::*;

struct MyCompaction;

impl CompactionStrategy for MyCompaction {
    fn compact(
        &self,
        messages: Vec<AgentMessage>,
        config: &ContextConfig,
    ) -> Vec<AgentMessage> {
        // Your logic here — then optionally delegate to the default:
        compact_messages(messages, config)
    }
}

let agent = Agent::from_config(ModelConfig::anthropic("claude-sonnet-5", "Claude Sonnet 5"))
    .with_compaction_strategy(MyCompaction);
```

The strategy is called once per turn, right before the LLM call, whenever `context_config` is `Some`. When `compaction_strategy` is `None`, `DefaultCompaction` (which wraps `compact_messages()`) is used automatically.

### Use Cases

**Memory-aware compaction** — Index messages into a vector store before they're dropped, so the agent can recall them later via a search tool:

```rust
struct MemoryAwareCompaction {
    memory: Arc<dyn MemoryStore>,
}

impl CompactionStrategy for MemoryAwareCompaction {
    fn compact(
        &self,
        messages: Vec<AgentMessage>,
        config: &ContextConfig,
    ) -> Vec<AgentMessage> {
        let compacted = compact_messages(messages.clone(), config);

        // Index what was dropped
        let dropped: Vec<_> = messages.iter()
            .filter(|m| !compacted.contains(m))
            .collect();
        if !dropped.is_empty() {
            self.memory.index(dropped);
        }

        compacted
    }
}
```

**Semantic pointer compaction** — Replace dropped messages with a marker so the agent knows context was lost:

```rust
struct SemanticPointerCompaction;

impl CompactionStrategy for SemanticPointerCompaction {
    fn compact(
        &self,
        messages: Vec<AgentMessage>,
        config: &ContextConfig,
    ) -> Vec<AgentMessage> {
        let compacted = compact_messages(messages.clone(), config);
        let dropped_count = messages.len() - compacted.len();

        if dropped_count == 0 {
            return compacted;
        }

        // Insert a marker after the first kept messages
        let mut result = compacted;
        let insert_at = config.keep_first.min(result.len());
        result.insert(insert_at, AgentMessage::Custom(
            CustomMessage::new("compaction_marker", serde_json::json!({
                "dropped": dropped_count,
                "note": format!("{} earlier messages were compacted", dropped_count),
            }))
        ));
        result
    }
}
```

**Priority-preserving compaction** — Never drop messages containing important keywords:

```rust
struct PriorityPreservingCompaction {
    preserve_keywords: Vec<String>,
}

impl CompactionStrategy for PriorityPreservingCompaction {
    fn compact(
        &self,
        messages: Vec<AgentMessage>,
        config: &ContextConfig,
    ) -> Vec<AgentMessage> {
        let (priority, normal): (Vec<_>, Vec<_>) = messages.into_iter()
            .partition(|m| self.is_priority(m));

        let mut compacted = compact_messages(normal, config);

        // Re-insert priority messages — they're never dropped
        for msg in priority {
            compacted.push(msg);
        }
        compacted
    }
}
```

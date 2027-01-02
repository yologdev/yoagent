# Anthropic Provider

`AnthropicProvider` implements the Anthropic Messages API with SSE streaming.

## Usage

```rust
use yoagent::provider::ModelConfig;

let agent = Agent::from_config(ModelConfig::anthropic("claude-sonnet-5", "Claude Sonnet 5"));
```

## Features

### Streaming SSE

Uses `reqwest-eventsource` to parse Anthropic's SSE stream, with the library's
own reconnect disabled: a dropped stream is a `ProviderError`, and the agent
loop decides whether to retry, so a completion request is never re-sent behind
its back. Events handled:

- `message_start` — Input token usage, cache stats
- `content_block_start` — Text, thinking, `redacted_thinking`, or tool_use block
- `content_block_delta` — Text, thinking, input JSON, or signature deltas
- `content_block_stop` — Block complete
- `message_delta` — Stop reason, output usage
- `message_stop` — Stream complete

Blocks are kept in the order the API sends them, each at its own position in
`Content`. A block type this provider does not surface (server-side tool
blocks, `fallback`, anything added to the API later) is skipped with one
warning per type that names it; it leaves no placeholder, and the blocks after
it keep their deltas. An unknown delta type is dropped the same way.

### Thinking

Set `thinking_level` to enable thinking. By default the provider sends
**adaptive thinking** (`thinking: {"type": "adaptive"}`), which the current
model generation requires (Claude Fable 5/5.1/5.2, Opus 5.5, Opus 5, Opus 4.7/4.8,
Sonnet 5/5.5 and Haiku 5.5 reject budget-based thinking with a 400). The level maps to an
`output_config.effort` hint:

| Level | Effort |
|-------|--------|
| `Minimal`, `Low` | `low` |
| `Medium` | `medium` |
| `High` | `high` |
| `XHigh` | `xhigh` |
| `Max` | `max` |

The two top levels are not on every model: per Anthropic's effort guide,
Claude 4.7 and later take both, while Opus 4.6, Sonnet 4.6 and Mythos Preview
take `max` but not `xhigh`. `AnthropicCompat` declares this with two flags,
`supports_xhigh_effort` and `supports_max_effort` (both on by default), and a
level the model lacks is sent as the nearest one below it — never a higher
one, so `XHigh` on Opus 4.6 is `high`, not `max`:

| Model | `XHigh` sent as | `Max` sent as |
|-------|-----------------|---------------|
| Claude 4.7 and later | `xhigh` | `max` |
| Opus 4.6, Sonnet 4.6, Mythos Preview | `high` (clamped) | `max` |

`ModelConfig::anthropic(id, ..)` and the OpenCode constructors infer the
flags from the id (`AnthropicCompat::for_claude_id`), and the `claude_*`
presets carry the same values. A config with no `AnthropicCompat` (a custom
gateway, or a Claude id with a vendor prefix such as
`anthropic/claude-opus-4-6`) keeps both on, and so does a config stored by a
version before the flags existed. Set them yourself there:

```rust
use yoagent::provider::AnthropicCompat;
use yoagent::ThinkingLevel;

// A model that takes `max` but not `xhigh`.
let compat = AnthropicCompat::default().with_xhigh_effort(false);
assert_eq!(compat.effort(ThinkingLevel::XHigh), Some("high"));
```

A clamp is logged once per model and clamp with `tracing::warn!`. To know
before sending, ask `AnthropicCompat::effort(level)`: it returns the effort
string a request that thinks will carry (`None` for `Off` and for
budget-based thinking). `effort(ThinkingLevel::XHigh)` other than `"xhigh"`,
or `effort(ThinkingLevel::Max)` other than `"max"`, is a clamp.

**`ThinkingLevel::Off` does not always mean no thinking.** `Off` omits the
`thinking` field; it never sends `{"type": "disabled"}`. On Claude Opus 5.5,
Sonnet 5.5, Fable 5.1 and Fable 5.2 thinking is always on and cannot be disabled
(the API rejects `disabled` and budget-based thinking), so an `Off` request still
thinks at the model's default effort: `medium` on Opus 5.5, `high` on Sonnet 5.5
and Fable 5.1. Opus 5 and Haiku 5.5 (at `medium`) also think whenever the field
is absent. The thinking tokens count against
`max_tokens` and bill as output. To think less, pick a low level (`Low` sends
`effort: low`) rather than `Off`.

Pre-4.6 models (Sonnet 4.5, Opus 4.5, Haiku 4.5 and earlier Claude 4) accept
only budget-based thinking and reject `{"type": "adaptive"}` with a 400.
`ModelConfig::claude_haiku_4_5()` selects it, and so does a bare
`ModelConfig::anthropic(id, ..)` for any pre-4.6 Claude id: it infers the
options from the id (`AnthropicCompat::for_claude_id`). If you set
`config.anthropic` yourself, start from that rather than
`AnthropicCompat::legacy()`, which also turns native structured outputs off:

```rust
let mut config = ModelConfig::anthropic("claude-sonnet-4-5", "Claude Sonnet 4.5");
// Already inferred; to change one option, keep the rest:
config.anthropic = Some(AnthropicCompat::for_claude_id("claude-sonnet-4-5").with_bearer_auth(true));
```

Legacy budgets: `Minimal`/`Low` 1,024 (the API minimum), `Medium` 2,048,
`High` 8,192, `XHigh` 16,384, `Max` 30,720. On this provider `max_tokens` is
automatically raised to budget + 1,024 when needed (`Max` stops at 30,720 so
that budget + 1,024 still fits Opus 4/4.1's 32,000-token output ceiling).
Bedrock uses the same budgets and the same `max_tokens` rule (with thinking on).

Thinking content is streamed as `Content::Thinking` with a cryptographic `signature` for verification.

When the API safety-redacts reasoning it returns a `redacted_thinking` block
instead: no text, an opaque encrypted `data` string that arrives whole in
`content_block_start` (there is no delta type for it). It is kept as a
`Content::Thinking` with empty `thinking`, `redacted: Some(data)` and
`redacted_protocol: Some(ApiProtocol::AnthropicMessages)`, and sent back as
`{"type": "redacted_thinking", "data": ...}`, unmodified and in its original
position — within a tool-use turn the API rejects thinking blocks, redacted
ones included, that were dropped, reordered or edited. Redacted reasoning from
another API (Amazon Bedrock's `redactedContent`), or of unknown origin (a
session saved before the protocol was recorded), is skipped, logged at debug.

### Structured Outputs

`Agent::prompt_structured` has two paths on this provider, selected by
`AnthropicCompat::native_structured_output`:

- **Native** (flag on, which every `ModelConfig::claude_*` preset sets, and
  `ModelConfig::anthropic` infers for Claude ids from 4.5): the
  schema is sent as `output_config.format = {"type": "json_schema", "schema": ...}`,
  in the same `output_config` object as the thinking `effort`. No tool is
  added or forced, thinking stays as requested, and the reply's text block is
  the JSON. Required on Claude Fable 5.1 and Opus 5.5, which reject forced
  `tool_choice` (`any` / `tool`) with a 400.
- **Tool-forcing** (flag off: Claude ids before 4.5, non-Claude ids, and
  `AnthropicCompat::default()`): a
  synthetic tool built from the schema is appended and forced with
  `tool_choice`, thinking is dropped for that request, and the agent loop
  unwraps the forced call into text. On the native path nothing is unwrapped:
  a call to a tool named after the schema is a real tool call and executes.

`AnthropicCompat::default()` leaves the flag off, as does
`ModelConfig::anthropic` for a non-Claude id, because gateways that speak the
Messages protocol may not accept `output_config.format`. See
[Structured Outputs](../concepts/structured-outputs.md) for the schema rules.

### Sampling parameters (Claude 4.7 and later)

Claude models from 4.7 on — Opus 4.7 and 4.8, Opus 5 and 5.5, Sonnet 5 and
5.5, Haiku 5.5, Fable — reject `temperature`, `top_p` and `top_k` with a
400. `ModelConfig::anthropic`, the OpenCode gateways and every preset built
on them (including `preset("bedrock", ..)` and `preset("openrouter", ..)`)
turn `ModelConfig::accepts_sampling_params` off for such an id, and the
agent loop then sends no temperature, whatever `with_temperature` says,
logging that at `warn` the first time per model. The flag is set when the
config is built: changing `id` afterwards does not recompute it, and a
config persisted before 0.27.3 loads with it on — rebuild it. Read the field
to tell a user their temperature was dropped; set it with
`with_accepts_sampling_params(false)` for another model that rejects it
(any other gateway — `openai_compat`, `local`, `ollama` — or a `custom`
config is never inferred; `ModelConfig::takes_sampling_params(id)` is the
rule the first-party constructors use, for applying it to such a config:
`.with_accepts_sampling_params(ModelConfig::takes_sampling_params(id))`). Claude 4.6 and earlier (Haiku 4.5 included)
still take a temperature.

### Claude Opus 5.5

`ModelConfig::claude_opus_5_5()` is not a drop-in replacement for Opus 5. The
API rejects, with a 400:

- `thinking: {"type": "disabled"}` and budget-based thinking. Thinking is
  always on (see above).
- forced `tool_choice` (`any` / `tool`). The preset uses native structured
  outputs, so `prompt_structured` works; nothing else in the crate forces a
  tool.
- `temperature`, `top_p` or `top_k` other than the default. The preset's
  `accepts_sampling_params` is off, so the agent loop sends no temperature.

Thinking blocks are tied to the model and the conversation prefix. The
provider sends them back unmodified, which the API requires, but switching a
session to or from Opus 5.5 with `Agent::set_model` carries blocks the other
model cannot read. Opus 5.5 reads Opus 5 and earlier Opus, Sonnet and Haiku
thinking, but not Fable's.

### Stop Reasons

Every documented Anthropic `stop_reason` maps explicitly:

| Wire value | `StopReason` | Notes |
|---|---|---|
| `end_turn`, `stop_sequence` | `Stop` | |
| `tool_use` | `ToolUse` | |
| `max_tokens` | `Length` | |
| `refusal` | `Refusal` | Sets `error_message`; see below |
| `model_context_window_exceeded` | `Error` | In-stream overflow; keeps the phrase `Message::is_context_overflow()` matches, so compaction-retry hooks still fire |
| `pause_turn` | `Error` | The model stopped mid-turn expecting the conversation to be re-sent. This transport cannot resume, so reporting it as a normal stop would return a truncated answer as though it were complete |

Anything unrecognized maps to `Stop` and is logged at `warn`, so a stop reason
added by Anthropic later is visible rather than silently treated as a finish.

**Refusals.** Models with safety classifiers (e.g. Claude Fable 5) can decline a
request with `stop_reason: "refusal"`. The agent loop stops the turn like a
normal `Stop`, and callers can match on the variant to retry on a fallback model.

### Tool Calls With Unusable Arguments

A tool call's arguments arrive as `input_json_delta` fragments and are assembled
at `content_block_stop`. When that assembly cannot happen — the accumulated text
is not valid JSON, or the `content_block_stop` event itself is unusable — the
turn fails with `StopReason::Error` and an `error_message` naming each affected
tool and quoting its input.

This matters because the alternative is silent: a tool executed with empty
arguments falls back to its defaults, so `list_files` asked for `/etc` would
list the working directory instead, with nothing in the response indicating the
model's actual input was dropped.

`agent_loop` returns on `StopReason::Error` before extracting tool calls, so
nothing executes. Every tool call in the message is replaced with a text block —
not just the unusable one — because the turn runs none of them, and a `tool_use`
block with no matching `tool_result` is rejected by the API on the *next*
request.

### Cache Control

Up to four `cache_control: {"type": "ephemeral"}` breakpoints (Anthropic's
limit), controlled by `CacheConfig` (default `CacheStrategy::Auto` enables
them all):

- **System prompt**
- **Last tool definition**
- **The history**: the latest earlier message that has a block able to carry a
  breakpoint (normally the second-to-last message), on its last such block
- **A bridge**, placed only after a large batch of tool calls: the message
  just before the newest assistant message, so the previous request's cache
  entry stays within Anthropic's ~20-block lookback

A breakpoint goes only on a text (non-empty), image, tool-use or tool-result
block. Anthropic rejects one on a `thinking` or `redacted_thinking` block, so a
message that ends in thinking is marked on its last block that can take one,
and a thinking-only message (a refused turn that kept only its reasoning, say)
is passed over: the history breakpoint moves to the message before it, and a
bridge that would land there is not placed.

`enabled: false` or `CacheStrategy::Disabled` places none; `Manual` switches
the system prompt, the tools and the messages (history and bridge together)
separately. On repeated calls only the newest message is processed at full
price. See [Prompt Caching](../concepts/prompt-caching.md).

## Configuration

| Setting | Value |
|---------|-------|
| API URL | `{base_url}/messages` (default `https://api.anthropic.com/v1/messages`) |
| API Version | `2023-06-01` |
| Auth Header | `x-api-key` (or `Authorization: Bearer` with `AnthropicCompat::bearer_auth` set / a custom `authorization` header in `ModelConfig.headers`); none for an empty key, so a keyless local endpoint works |
| Default Max Tokens | request `max_tokens`, else `ModelConfig.max_tokens`, else 8,192 |

Setting `ModelConfig.base_url` retargets the provider at any gateway that
speaks the Anthropic Messages protocol (e.g. OpenCode Zen/Go — see
[OpenCode Zen & Go](opencode.md)).

## Environment Variables

| Variable | Purpose |
|----------|---------|
| `ANTHROPIC_API_KEY` | API key |

Read by `Agent::from_config`; `with_api_key` overrides it. On wasm32 there are
no environment variables, so pass the key with `with_api_key` (see
[API keys](overview.md#api-keys)).

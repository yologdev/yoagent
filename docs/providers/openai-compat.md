# OpenAI Compatible Provider

`OpenAiCompatProvider` implements the OpenAI Chat Completions API. One implementation covers OpenAI, xAI, Groq, Cerebras, OpenRouter, Mistral, DeepSeek, MiniMax, Meta (Muse Spark), Z.ai, Qwen, Ollama, and any other compatible API.

For the first-class `ModelConfig::*` constructors and default model metadata, see [Model Presets](model-presets.md).

## Usage

Requires `StreamConfig.model_config`; its `compat` flags are optional (`None` uses `OpenAiCompat::default()`):

```rust
use yoagent::provider::ModelConfig;

// A named preset carries the model's real limits (1M context, 64K output);
// `ModelConfig::openai(id, name)` works for any id, with generic limits.
let agent = Agent::from_config(ModelConfig::gpt_5_5());
```

## OpenAiCompat Quirk Flags

Different providers have behavioral differences even though they share the same API:

```rust
pub struct OpenAiCompat {
    pub supports_store: bool,                   // not read: `store` is never sent
    pub supports_developer_role: bool,
    pub supports_reasoning_effort: bool,
    pub supports_thinking_control: bool,
    pub supports_usage_in_streaming: bool,      // not read: usage in the stream is always asked for
    pub max_tokens_field: MaxTokensField,       // MaxTokens or MaxCompletionTokens
    pub requires_tool_result_name: bool,
    pub requires_assistant_after_tool_result: bool,
    pub thinking_format: ThinkingFormat,        // no longer read; see "Thinking/Reasoning" below
    pub supports_prompt_cache_key: bool,
    pub replays_reasoning_content: bool,
    pub replays_reasoning_details: bool,        // OpenRouter; see "Reasoning sent back" below
    pub encrypted_reasoning: bool,              // Responses / Azure only; opt-in, see openai-responses.md
    pub replays_reasoning_items: bool,          // Responses / Azure only; opt-in, for gateways, see openai-responses.md
    pub max_reasoning_effort: ReasoningEffortCeiling, // High (default), XHigh, Max
}
```

`OpenAiCompat` is `#[non_exhaustive]`: start from a preset or
`Default::default()` and set fields.

## Provider Presets

| Provider | Constructor | Key Differences |
|----------|-------------|-----------------|
| OpenAI | `OpenAiCompat::openai()` | `developer` role, `max_completion_tokens`, `reasoning_effort` |
| xAI (Grok) | `OpenAiCompat::xai()` | Effort ceiling `xhigh` |
| Groq | `OpenAiCompat::groq()` | Standard defaults |
| Cerebras | `OpenAiCompat::cerebras()` | Standard defaults |
| OpenRouter | `OpenAiCompat::openrouter()` | `max_completion_tokens`, `reasoning_effort`; effort ceiling `max`; earlier reasoning sent back on requests with tools |
| Mistral | `OpenAiCompat::mistral()` | `max_tokens` field |
| DeepSeek | `OpenAiCompat::deepseek()` | `max_tokens`, `thinking`, `reasoning_effort`, 1M context window |
| MiniMax | `OpenAiCompat::minimax()` | Standard defaults, 1M context window |
| Meta (Muse Spark, Muse Wonder) | `OpenAiCompat::meta()` | `max_completion_tokens`, `reasoning_effort` |
| Z.ai (Zhipu) | `OpenAiCompat::zai()` | Standard defaults |
| Qwen | `OpenAiCompat::qwen()` | `max_tokens` field |
| Ollama | `OpenAiCompat::ollama()` | Inserts an empty assistant message after tool result runs |

`OpenAiCompat` presets are lower-level quirk flags. A provider is first-class when it also has a `ModelConfig::*` constructor; see [Model Presets](model-presets.md).

DeepSeek context caching is automatic on DeepSeek's side. yoagent does not send
`cache_control` markers for DeepSeek, but it does parse DeepSeek's
`prompt_cache_hit_tokens` and `prompt_cache_miss_tokens` usage fields into
`Usage.cache_read` and `Usage.input`.

## Adding a New Compatible Provider

1. Start from the defaults and set the quirks your provider has
   (`OpenAiCompat` is `#[non_exhaustive]`, so no struct literal):

```rust
use yoagent::provider::{model::MaxTokensField, OpenAiCompat};

let mut compat = OpenAiCompat::default();
compat.supports_usage_in_streaming = true;
compat.max_tokens_field = MaxTokensField::MaxCompletionTokens;
// set other flags as needed...
```

2. Create a `ModelConfig` that uses it:

```rust
let config = ModelConfig::openai_compat(
    "https://api.myprovider.com/v1",
    "my-model",
    "my-provider",
    compat,
);
```

## Thinking/Reasoning

With `supports_reasoning_effort`, `ThinkingLevel` becomes `reasoning_effort`.
How far up the ladder it goes is the model's declared
`max_reasoning_effort` (a `ReasoningEffortCeiling`):

| Level | Ceiling `High` (default) | Ceiling `XHigh` | Ceiling `Max` | DeepSeek-style (`supports_thinking_control`) |
|-------|------|------|------|------|
| `Off` | omitted¹ | omitted¹ | omitted¹ | omitted; `thinking: disabled` |
| `Minimal`, `Low` | `low` | `low` | `low` | `low` |
| `Medium` | `medium` | `medium` | `medium` | `medium` (DeepSeek rounds it up to `high`) |
| `High` | `high` | `high` | `high` | `high` |
| `XHigh` | `high` (clamped) | `xhigh` | `xhigh` | `high` (clamped) |
| `Max` | `high` (clamped) | `xhigh` (clamped) | `max` | `max` |

¹ Omitting the effort does not turn reasoning off on an OpenAI reasoning
model — it runs at the model's default, `medium` — and xAI's Grok cannot
disable reasoning at all (default `high`). The crate never sends OpenAI's
`none` rung, which several models (GPT-6 Astra, gpt-5, the o-series) reject
with HTTP 400. A clamped `XHigh`/`Max` is logged once per model and clamp
with `tracing::warn!`.

A model rejects an effort string it does not know rather than rounding it,
which is why the ceiling is declared per model and never guessed from the id.
Per OpenAI's model pages and Azure's reasoning guide (2026-09-25): `max` exists
on GPT-5.6 and GPT-6; `xhigh` on those plus GPT-5.5, GPT-5.4, gpt-5.2 and
gpt-5.1-codex-max; gpt-5 and gpt-5.1 top out at `high`. The `gpt_5_5()`
preset declares `XHigh`; `OpenAiCompat::xai()` declares `XHigh`, because xAI treats `xhigh`
as `high` on Grok models without the rung instead of rejecting it;
`OpenAiCompat::openrouter()` declares `Max`, because OpenRouter's API
reference lists every rung; a routed model may still reject one, in which
case lower the ceiling. For a
model with no preset:

```rust
use yoagent::provider::{ModelConfig, ReasoningEffortCeiling};

let mut config = ModelConfig::openai("gpt-5.4", "GPT-5.4");
let compat = config.compat.as_mut().unwrap();
compat.max_reasoning_effort = ReasoningEffortCeiling::XHigh;
```

The DeepSeek-style column needs both `supports_thinking_control` and
`supports_reasoning_effort`, and ignores `max_reasoning_effort`. DeepSeek's `reasoning_effort` accepts
`low`/`high`/`max`
([DeepSeek thinking-mode docs](https://api-docs.deepseek.com/guides/thinking_mode)).
DeepSeek itself maps a requested `xhigh` to `high`, so this crate sends `XHigh`
as `high` there too and only `Max` selects DeepSeek's `max` rung.

The OpenAI Responses and Azure OpenAI providers apply the same ceiling
columns, read from `ModelConfig::compat`.

To know what a level will be sent as before sending, ask the compat. Which
method depends on the config's `api`: `OpenAiCompat::chat_effort(level)` for
Chat Completions (`ApiProtocol::OpenAiCompletions`; `None` for `Off` and
without `supports_reasoning_effort`; the DeepSeek-style column with
`supports_thinking_control`) and `OpenAiCompat::responses_effort(level)` for
Responses and Azure (`None` only for `Off`). Both are pure — no warning — and
return the string in the table above. `None` means no effort field is sent;
`XHigh` answered with a string other than `"xhigh"`, or `Max` with one other
than `"max"`, is a clamp (on the DeepSeek-style ladder `XHigh` → `high` is the
provider's own mapping and is not logged):

```rust
use yoagent::provider::ModelConfig;
use yoagent::ThinkingLevel;

// Chat Completions, ceiling not raised: `Max` is clamped to `high`.
let config = ModelConfig::openai("gpt-5.4", "GPT-5.4");
let compat = config.compat.clone().unwrap_or_default();
assert_eq!(compat.chat_effort(ThinkingLevel::Max), Some("high"));
```

A config whose `compat` is `None` is sent with `OpenAiCompat::default()`, which
is what `unwrap_or_default()` asks: on Chat Completions that sends no effort at
all, on Responses and Azure it is a `high` ceiling.

Streamed reasoning text is read the same way for every preset, from the first
of these a chunk carries: `delta.reasoning_content` (DeepSeek, Qwen),
`delta.reasoning` (xAI, OpenRouter), then the `reasoning.text` and `reasoning.summary`
entries of `delta.reasoning_details` (OpenRouter). A server that sends the same text in
two of them is read once. `ThinkingFormat` no longer selects the field; it is
kept so stored configs still load.

### Reasoning sent back

By default a turn's reasoning is shown and not sent again. Two presets send
it back, and only on requests that carry tools:

- **DeepSeek** (`replays_reasoning_content`): every earlier turn's reasoning
  text goes back as `reasoning_content`, which its thinking mode requires.
- **OpenRouter** (`replays_reasoning_content` and
  `replays_reasoning_details`): plain reasoning text goes back as
  `reasoning_content`, which OpenRouter reads as `reasoning`. A turn whose
  `reasoning_details` held something a string cannot carry (a signature, a
  summary, encrypted data) is stored with those entries and goes back as
  `reasoning_details`, unmodified and in the order received, in place of the
  string. Stored entries go only to the endpoint and model id they came from:
  after a model switch that turn sends no reasoning at all.

Streamed `reasoning_details` arrive in fragments; an entry continues the
earlier one of the same `type` and `index`. That joining rule is
yoagent's reading of OpenRouter's "built by concatenating all chunks in
order". The plain-text path has run against OpenRouter; the signed and
encrypted path is tested against a mock server only. A turn whose encrypted
data was streamed as `[REDACTED]` is not stored. To send nothing back, clear
both flags on the config's `compat`.

## Local Servers (LM Studio, Ollama, llama.cpp, vLLM)

Use `ModelConfig::ollama()` for Ollama, or `ModelConfig::local()` for any other local OpenAI-compatible server. No API key required:

```rust
use yoagent::agent::Agent;
use yoagent::provider::ModelConfig;

// The `local` provider resolves to an empty API key automatically — none needed.
let agent = Agent::from_config(ModelConfig::local("http://localhost:1234/v1", "my-model"));
```

For Ollama:

```rust
let agent = Agent::from_config(ModelConfig::ollama("http://localhost:11434/v1", "llama3.1:8b"));
```

Or via the CLI example:

```bash
cargo run --example cli -- --api-url http://localhost:1234/v1 --model my-model
```

For locally deployed open-source model families, keep the local endpoint and choose the model-family compat profile:

```rust
let qwen_local = ModelConfig::openai_compat(
    "http://localhost:1234/v1",
    "qwen3-local",
    "qwen",
    OpenAiCompat::qwen(),
);
```

Serving-layer quirks and model-family quirks can be combined because `OpenAiCompat` fields are public:

```rust
let mut compat = OpenAiCompat::qwen();
compat.requires_assistant_after_tool_result = true;

let qwen_on_ollama = ModelConfig::openai_compat(
    "http://localhost:11434/v1",
    "qwen2.5-coder:7b",
    "ollama",
    compat,
);
```

## GitHub Copilot (bring-your-own-token)

> **Terms of service.** `api.githubcopilot.com` is intended for use through official
> GitHub Copilot editor integrations. Accessing it from a third-party agent is against
> GitHub's Copilot terms of service and may result in token revocation or account
> suspension. yoagent does **not** ship a first-class Copilot preset for this reason.
> The configuration below is documented only for users who understand and accept that
> risk. Use at your own discretion.

Copilot's chat endpoint is OpenAI Chat Completions–shaped, so it works with
`OpenAiCompatProvider` given the right base URL, integration headers, and a valid
Copilot token as the API key:

```rust
use yoagent::agent::Agent;
use yoagent::provider::{ModelConfig, OpenAiCompat};

let mut config = ModelConfig::openai_compat(
    "https://api.githubcopilot.com",
    "gpt-5.5",
    "copilot",
    OpenAiCompat::openai(),
);
// Copilot fingerprints clients via these headers; they are required.
config.headers.insert("Copilot-Integration-Id".into(), "vscode-chat".into());
config.headers.insert("Editor-Version".into(), "Neovim/0.10.0".into());

let agent = Agent::from_config(config)
    .with_api_key(copilot_token); // see below
```

**The API key is a short-lived Copilot token, not your GitHub token.** You obtain it by
exchanging a GitHub OAuth token (from the device-login flow, or from the local Copilot
config under `~/.config/github-copilot/`) at
`https://api.github.com/copilot_internal/v2/token`. That token **expires after ~25–30
minutes**.

yoagent has no built-in credential refresh — `api_key` is static for the life of the
provider (`Authorization: Bearer {api_key}`). For anything longer than a single short
turn, **you** must exchange and refresh the token yourself and rebuild the agent's config
with a fresh token before it expires; otherwise long runs will fail with `401`.

## Stop reasons

`finish_reason` maps to `StopReason`: `stop` → `Stop`, `length` → `Length`,
`tool_calls` → `ToolUse`, and `content_filter` → `Refusal`, with the
assistant message's `error_message` set to say the content filter stopped the
response. A turn that carries tool calls is reported as `ToolUse` unless it
ended on `length` or `content_filter`. A usage token count sent as explicit
`null` reads as 0 instead of dropping the chunk.

A failure reported inside the stream is an error, not a finished answer: a
chunk with an `error` object (OpenRouter and other gateways send one, with a
string or numeric `code`) and `finish_reason: "error"` both fail the turn. A
rate limit or overload among them (`rate_limit_exceeded`, a numeric 503/529,
…) is retried, and so is a gateway error (a numeric 502/504, unless its text
names the model's own deadline); anything else is final.

## Auth

Uses `Authorization: Bearer {api_key}` header. Extra headers can be added via `ModelConfig.headers`.

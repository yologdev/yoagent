//! Model configuration and provider compatibility flags.

use crate::types::ThinkingLevel;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Which API protocol a model uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApiProtocol {
    AnthropicMessages,
    OpenAiCompletions,
    OpenAiResponses,
    AzureOpenAiResponses,
    GoogleGenerativeAi,
    GoogleVertex,
    BedrockConverseStream,
}

impl std::fmt::Display for ApiProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AnthropicMessages => write!(f, "anthropic_messages"),
            Self::OpenAiCompletions => write!(f, "openai_completions"),
            Self::OpenAiResponses => write!(f, "openai_responses"),
            Self::AzureOpenAiResponses => write!(f, "azure_openai_responses"),
            Self::GoogleGenerativeAi => write!(f, "google_generative_ai"),
            Self::GoogleVertex => write!(f, "google_vertex"),
            Self::BedrockConverseStream => write!(f, "bedrock_converse_stream"),
        }
    }
}

/// Whether an OpenAI model id names a reasoning model, for
/// [`ModelConfig::openai_responses`]. `false` only for the known
/// non-reasoning families (`gpt-3*`, `gpt-4*` — incl. `gpt-4o*` and
/// `gpt-4.1*` —, `chatgpt-*`, and `*-chat*` such as `gpt-5-chat-latest`);
/// every other id, an unknown one included, is taken as reasoning. A
/// provider prefix (`openai/…`) and case are ignored.
pub(crate) fn openai_id_is_reasoning(id: &str) -> bool {
    let id = id.rsplit('/').next().unwrap_or(id).to_ascii_lowercase();
    let non_reasoning = id.starts_with("gpt-3")
        || id.starts_with("gpt-4")
        || id.starts_with("chatgpt-")
        || id.contains("-chat");
    !non_reasoning
}

/// Cost per million tokens (input/output).
///
/// # A cache rate left at zero bills at the input rate
///
/// `cache_read_per_million` or `cache_write_per_million` at `0.0` means "not
/// separately priced", and [`cost_usd`](Self::cost_usd) bills those tokens at
/// the applicable input rate — the base `input_per_million`, or a
/// [`ContextTier`]'s own `input_per_million` when that tier applies (a tier's
/// zero cache rate falls back to the tier's input rate, never to a base cache
/// rate). A vendor with no separate cache-write charge (OpenAI before
/// GPT-5.6, Meta) is priced correctly without setting one, and a missing
/// rate can no longer bill cached tokens as free. The rule applies only
/// where the input rate is non-zero, so a fully zero config still costs $0.
/// There is therefore no way to say "cache reads are free but input is
/// not"; set a tiny positive rate if a vendor ever charges that.
///
/// # This crate carries no rates
///
/// **Nothing is priced by default**: constructors leave `cost` at `None`
/// until the process installs a price table — live with
/// `prices::enable_live` (native), or its own with
/// [`global::install_override`](crate::provider::prices::global::install_override)
/// or the `YOAGENT_PRICES` environment variable (all apply to configs built
/// afterwards). Per config, use [`ModelConfig::with_prices`] and
/// [`ModelConfig::reprice`], or set `cost` directly. See
/// [`prices`](crate::provider::prices).
///
/// Vendors reprice, and a number compiled into a release cannot notice —
/// `claude_sonnet_5` once shipped Sonnet 4.6's rates across 18 releases
/// (v0.9.0 through v0.16.5), overstating every `cost_usd` for that model by
/// 50%, and nothing detected it. So the rates come from data the caller
/// chooses and keeps current, never from this crate.
///
/// # Context tiers
///
/// Some vendors charge more above a prompt-size threshold. Set
/// [`context_tiers`](Self::context_tiers) and `cost_usd` selects by the request's
/// prompt tokens (`input + cache_read + cache_write`).
///
/// A price table states them per model (`"tiers"`); a models.dev table maps
/// its own tier data.
///
/// Note the derivation: prompt size is `input + cache_read + cache_write`, which
/// holds only where the provider subtracts cached tokens out of `input`.
/// `bedrock.rs` populates neither cache field, so a heavily-cached prompt reads
/// small there and would select the cheap tier. Fix that before tiering a model
/// Bedrock serves.
///
/// `ModelConfig::cost` is a public field and `CostConfig` is `Deserialize`, so
/// a caller can set it for a negotiated rate, or load rates from
/// configuration:
///
/// ```
/// # use yoagent::provider::{CostConfig, ModelConfig, PriceTable};
/// use yoagent::provider::prices::global;
/// # global::clear_override(); // ignore a developer's YOAGENT_PRICES
/// // Install the rates you pay; a preset built afterwards is priced.
/// let _ = global::install_override(PriceTable::from_json_str(
///     r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5":
///         {"input": 2.0, "output": 10.0, "cache_read": 0.2, "cache_write": 2.5}}}}"#,
/// ).unwrap());
/// // Adjust one rate and keep the rest.
/// let mut config = ModelConfig::claude_sonnet_5();
/// config
///     .cost
///     .get_or_insert_with(CostConfig::default)
///     .input_per_million = 1.80; // your negotiated rate
/// assert_eq!(config.cost.as_ref().unwrap().output_per_million, 10.0);
///
/// // A model the price table does not list has no price (`cost: None`).
/// // `get_or_insert_with` works here too — `if let Some(c) =
/// // config.cost.as_mut()` would silently do nothing — but set every rate
/// // you pay, since the rest start at zero (an unset cache rate then bills
/// // at the input rate):
/// let mut mistral = ModelConfig::mistral("mistral-large-latest", "Mistral Large");
/// assert!(mistral.cost.is_none());
/// // The rates you pay, from Mistral's pricing page (these are placeholders).
/// mistral.cost = Some(CostConfig::new(2.0, 6.0).with_cache_read(0.2));
/// assert_eq!(mistral.cost.as_ref().unwrap().input_per_million, 2.0);
///
/// // A model you run for free is `Some` with zero rates, and costs $0:
/// let mut local = ModelConfig::local("http://localhost:1234/v1", "qwen3");
/// local.cost = Some(CostConfig::new(0.0, 0.0));
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CostConfig {
    pub input_per_million: f64,
    pub output_per_million: f64,
    /// Rate for cache-hit prompt tokens. `0.0` (the default) bills them at
    /// `input_per_million`; see [the zero-rate rule](CostConfig#a-cache-rate-left-at-zero-bills-at-the-input-rate).
    #[serde(default)]
    pub cache_read_per_million: f64,
    /// Rate for prompt tokens written to the cache. `0.0` (the default)
    /// bills them at `input_per_million`; see
    /// [the zero-rate rule](CostConfig#a-cache-rate-left-at-zero-bills-at-the-input-rate).
    #[serde(default)]
    pub cache_write_per_million: f64,
    /// Rates that replace the above once a request's prompt exceeds a
    /// threshold, ascending by threshold. Empty means one flat rate at every
    /// size.
    ///
    /// A `Vec` rather than a single tier because vendors publish multi-step
    /// schedules and models.dev already represents this as an array — making
    /// it one tier would buy a second breaking release the first time a
    /// three-tier model appears, and it would break the serde key as well as
    /// the field type, invalidating every persisted config.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_tiers: Vec<ContextTier>,
}

/// Higher rates charged above a context threshold.
///
/// OpenAI prices gpt-5.5 at $5/$30 below 272K prompt tokens and $10/$45 above
/// it, and the GPT-6 models at 2x input and cache rates and 1.5x output above
/// the same line — published as *columns* on the same pricing row, which is
/// easy to miss if you go looking for a second row. A flat `CostConfig` under-bills those
/// requests by 2x on input, and this crate's whole compaction subsystem exists
/// to run agents at high context, so the case is central rather than exotic.
///
/// The threshold is compared against the request's **prompt** tokens —
/// `input + cache_read + cache_write` — not the total including output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ContextTier {
    /// Prompt tokens above which the tier rates apply.
    pub above_prompt_tokens: u64,
    pub input_per_million: f64,
    pub output_per_million: f64,
    /// Cache-hit rate above the threshold. `0.0` bills at **this tier's**
    /// `input_per_million`, as for [`CostConfig::cache_read_per_million`].
    #[serde(default)]
    pub cache_read_per_million: f64,
    /// Cache-write rate above the threshold. `0.0` bills at **this tier's**
    /// `input_per_million`, as for [`CostConfig::cache_write_per_million`].
    #[serde(default)]
    pub cache_write_per_million: f64,
}

impl ContextTier {
    /// A tier's threshold and the two rates every tier has.
    ///
    /// Cache rates are added with [`with_cache_read`](Self::with_cache_read)
    /// and [`with_cache_write`](Self::with_cache_write), mirroring
    /// [`CostConfig::new`] and for the same reason. A cache rate left unset
    /// bills at this tier's input rate (see [`CostConfig`]).
    ///
    /// `above_prompt_tokens` is exclusive: a prompt exactly at the threshold
    /// stays on the band below, matching how vendors publish `>272K`.
    pub fn new(above_prompt_tokens: u64, input_per_million: f64, output_per_million: f64) -> Self {
        debug_assert!(
            above_prompt_tokens > 0,
            "a tier at 0 applies to every request, making the base rates dead code"
        );
        Self {
            above_prompt_tokens,
            input_per_million,
            output_per_million,
            cache_read_per_million: 0.0,
            cache_write_per_million: 0.0,
        }
    }

    /// Rate for reading a cached prompt prefix above this threshold.
    pub fn with_cache_read(mut self, per_million: f64) -> Self {
        self.cache_read_per_million = per_million;
        self
    }

    /// Rate for writing a prompt prefix into the cache above this threshold.
    pub fn with_cache_write(mut self, per_million: f64) -> Self {
        self.cache_write_per_million = per_million;
        self
    }

    /// Whether this tier sets any rate. Mirrors [`CostConfig::is_configured`].
    pub fn is_configured(&self) -> bool {
        self.input_per_million != 0.0
            || self.output_per_million != 0.0
            || self.cache_read_per_million != 0.0
            || self.cache_write_per_million != 0.0
    }
}

impl CostConfig {
    /// The two rates every priced model has.
    ///
    /// Cache rates are set with [`with_cache_read`](Self::with_cache_read) and
    /// [`with_cache_write`](Self::with_cache_write) rather than as positional
    /// arguments. Four same-typed `f64`s in a row is a transposition waiting to
    /// happen, and no vendor publishes them in one order: Anthropic lists
    /// input / cache write / cache read / output, OpenAI lists input / cached
    /// input / output. Transcribing top-to-bottom from either page produced a
    /// wrong-but-compiling config, and `is_configured` returns `true` for a
    /// transposed one, so every downstream guard passes. That is exactly how
    /// `claude_sonnet_5` billed 50% high for 18 releases. Two arguments still
    /// transpose, but output is always dearer than input, so the mistake is
    /// visible.
    ///
    /// `CostConfig` is `#[non_exhaustive]`, so downstream crates build it here
    /// rather than with a struct literal.
    pub fn new(input_per_million: f64, output_per_million: f64) -> Self {
        Self {
            input_per_million,
            output_per_million,
            cache_read_per_million: 0.0,
            cache_write_per_million: 0.0,
            context_tiers: Vec::new(),
        }
    }

    /// Rate for reading a cached prompt prefix. Unset (`0.0`), cache reads
    /// bill at the input rate.
    pub fn with_cache_read(mut self, per_million: f64) -> Self {
        self.cache_read_per_million = per_million;
        self
    }

    /// Rate for writing a prompt prefix into the cache. Unset (`0.0`), cache
    /// writes bill at the input rate — right for a vendor with no separate
    /// write charge.
    pub fn with_cache_write(mut self, per_million: f64) -> Self {
        self.cache_write_per_million = per_million;
        self
    }

    /// Charge higher rates above a prompt-size threshold.
    ///
    /// Repeatable. Tiers are kept sorted by threshold so `cost_usd` can take
    /// the last one the prompt clears, and so declaration order cannot change
    /// what a config costs.
    pub fn with_context_tier(mut self, tier: ContextTier) -> Self {
        self.context_tiers.push(tier);
        self.context_tiers.sort_by_key(|t| t.above_prompt_tokens);
        self
    }

    /// Whether any rate is set.
    ///
    /// Not a "known price" check. In memory an all-zero `CostConfig` means
    /// **free**, and unknown pricing is `ModelConfig::cost == None`. This
    /// predicate matters at one point: deserializing a `ModelConfig`, where an
    /// all-zero `cost` object is the pre-0.19 encoding of "unknown" and loads
    /// as `None` (see [`ModelConfig::cost`]).
    pub fn is_configured(&self) -> bool {
        self.input_per_million != 0.0
            || self.output_per_million != 0.0
            || self.cache_read_per_million != 0.0
            || self.cache_write_per_million != 0.0
            // A config priced only above its threshold is still priced.
            // Without this, "free below 272K, paid above" reports as unknown
            // and bills every request at $0.
            || self.context_tiers.iter().any(|t| t.is_configured())
    }

    /// Dollar cost of a usage record at these per-million-token rates.
    ///
    /// A cache rate of `0.0` bills at the applicable band's input rate (see
    /// [the zero-rate rule](CostConfig#a-cache-rate-left-at-zero-bills-at-the-input-rate)).
    ///
    /// Consumed by [`crate::Agent::session_cost_usd`]; also usable directly
    /// in `after_turn` callbacks for per-turn cost tracking.
    pub fn cost_usd(&self, usage: &crate::types::Usage) -> f64 {
        // Prompt size, which is what a context tier is priced against — every
        // caller passes one request's usage, so no extra parameter is needed.
        let prompt = usage.input + usage.cache_read + usage.cache_write;
        // The last tier the prompt clears. `with_context_tier` keeps the vec
        // sorted, so this is the most expensive applicable band.
        let tier = self
            .context_tiers
            .iter()
            .rfind(|t| prompt > t.above_prompt_tokens);
        let (input, output, cache_read, cache_write) = match tier {
            Some(t) => (
                t.input_per_million,
                t.output_per_million,
                t.cache_read_per_million,
                t.cache_write_per_million,
            ),
            None => (
                self.input_per_million,
                self.output_per_million,
                self.cache_read_per_million,
                self.cache_write_per_million,
            ),
        };
        // A zero cache rate means "not separately priced": bill at this
        // band's input rate. With a zero input rate this is still zero.
        let or_input = |rate: f64| if rate == 0.0 { input } else { rate };
        let (cache_read, cache_write) = (or_input(cache_read), or_input(cache_write));
        (usage.input as f64 * input
            + usage.output as f64 * output
            + usage.cache_read as f64 * cache_read
            + usage.cache_write as f64 * cache_write)
            / 1_000_000.0
    }
}

impl Default for CostConfig {
    fn default() -> Self {
        Self {
            input_per_million: 0.0,
            output_per_million: 0.0,
            cache_read_per_million: 0.0,
            cache_write_per_million: 0.0,
            context_tiers: Vec::new(),
        }
    }
}

/// How a provider handles the `max_tokens` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    #[default]
    MaxTokens,
    MaxCompletionTokens,
}

/// How a provider formats thinking/reasoning output.
///
/// No longer read by this crate, on either the request or the stream side;
/// kept so stored configs load. The stream reader does not depend on it: every format's reasoning text
/// is read from `delta.reasoning_content`, else `delta.reasoning`, else the
/// `reasoning.text` and `reasoning.summary` entries of
/// `delta.reasoning_details`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingFormat {
    #[default]
    OpenAi,
    Xai,
    Qwen,
}

/// The highest OpenAI reasoning-effort rung a model accepts.
///
/// OpenAI's effort ladder grew rungs model by model, and a model rejects a
/// value it does not know with a 400 rather than rounding it. The rungs above
/// `high`, per OpenAI's model pages and Azure's reasoning guide ("max works
/// only with GPT-6 or GPT-5.6 models and the Responses API. xhigh works only
/// with GPT-6, GPT-5.6, GPT-5.5, GPT-5.4, and gpt-5.1-codex-max models"):
///
/// | Ceiling | Models (checked 2026-09-25) |
/// |---------|--------|
/// | `High`  | gpt-5, gpt-5.1, o-series, and any model not listed |
/// | `XHigh` | gpt-5.2, gpt-5.4, gpt-5.4-mini, gpt-5.5, gpt-5.1-codex-max |
/// | `Max`   | the GPT-5.6 and GPT-6 families |
///
/// This is a declared capability, never inferred from the model id: a preset
/// sets it, and a caller on a generic constructor sets it for their model.
/// [`ThinkingLevel::XHigh`] sends `xhigh` when the ceiling is at least
/// `XHigh`, else `high`; [`ThinkingLevel::Max`] sends the ceiling itself
/// (`max`, `xhigh` or `high`). Levels at or below `High` are unaffected.
///
/// The default, `High`, is the behaviour before this type existed, and what
/// a persisted [`OpenAiCompat`] without the field deserializes to. Marked
/// `#[non_exhaustive]` so the next rung is not a breaking change.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ReasoningEffortCeiling {
    /// Tops out at `high`. `XHigh` and `Max` are clamped to `high`.
    #[default]
    High,
    /// Accepts `xhigh`. `Max` is sent as `xhigh`.
    XHigh,
    /// Accepts `max` (and `xhigh`).
    Max,
}

/// Compatibility flags for OpenAI-compatible providers.
/// Different providers have different quirks even though they share the same base API.
///
/// Marked `#[non_exhaustive]`: this is the crate's most literal instance of a
/// growing quirk list — every new provider difference adds a flag, and without
/// the attribute each one is a downstream break. Construct from a preset
/// ([`OpenAiCompat::openai`], [`OpenAiCompat::deepseek`], …) or
/// [`Default::default`] and adjust fields. New flags carry `#[serde(default)]`
/// so persisted configs keep deserializing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OpenAiCompat {
    /// Supports the `store` parameter for conversation persistence.
    pub supports_store: bool,
    /// Supports `developer` role (system-level instructions).
    pub supports_developer_role: bool,
    /// Supports `reasoning_effort` parameter.
    pub supports_reasoning_effort: bool,
    /// Supports DeepSeek-style `thinking` mode control.
    #[serde(default)]
    pub supports_thinking_control: bool,
    /// Includes usage data in streaming responses.
    pub supports_usage_in_streaming: bool,
    /// Which field name to use for max tokens.
    pub max_tokens_field: MaxTokensField,
    /// Tool results must include a `name` field.
    pub requires_tool_result_name: bool,
    /// Must insert an assistant message after tool results.
    #[serde(default)]
    pub requires_assistant_after_tool_result: bool,
    /// How thinking/reasoning content is formatted in streaming. Kept for
    /// stored configs; see [`ThinkingFormat`].
    pub thinking_format: ThinkingFormat,
    /// Accepts OpenAI's `prompt_cache_key` for routing cache lookups.
    ///
    /// Off by default: the field is OpenAI's, and a strict compat server that
    /// validates unknown keys would reject the whole request rather than
    /// ignore it. Providers that cache automatically (DeepSeek, Groq) lose
    /// nothing by leaving this off — they were never reading it.
    #[serde(default)]
    pub supports_prompt_cache_key: bool,
    /// Sends an assistant turn's thinking back as `reasoning_content` when the
    /// request carries tools.
    ///
    /// DeepSeek's thinking mode requires it: "for requests carrying the tools
    /// parameter, the reasoning_content must be fully passed back to the API in
    /// all subsequent requests — even for turns where the model did not perform
    /// a tool call. If your code does not correctly pass back
    /// reasoning_content, the API will return a 400 error"
    /// (<https://api-docs.deepseek.com/guides/thinking_mode>). Without tools
    /// DeepSeek ignores the field, so it is not sent then.
    ///
    /// Off by default: `reasoning_content` is not an OpenAI request field, and
    /// a strict server may reject it. Set by [`OpenAiCompat::deepseek`].
    /// A config persisted before this flag existed deserializes it as `false`;
    /// re-create DeepSeek compat from the preset.
    #[serde(default)]
    pub replays_reasoning_content: bool,
    /// Chat Completions: keep a response's `reasoning_details` (OpenRouter's
    /// structured reasoning: signed text, summaries, encrypted data) and send
    /// them back, as received, on later requests that carry tools.
    ///
    /// OpenRouter: "Use `reasoning_details` when working with models that
    /// return special reasoning types (such as encrypted or summarized)", and
    /// of the blocks, "you cannot rearrange or modify the sequence"
    /// (<https://openrouter.ai/docs/use-cases/reasoning-tokens>). A turn's
    /// details are kept only when they hold something a plain string cannot
    /// carry (an entry that is not `reasoning.text`, or a signature); a
    /// turn of plain reasoning text is covered by
    /// [`replays_reasoning_content`](Self::replays_reasoning_content).
    /// Streamed fragments are joined: an entry continues the earlier one of
    /// the same `type` and `index` (without an `index`, the one just before
    /// it), its `text`, `summary`, `data` and `signature` appended. That rule is this crate's
    /// reading of "built by concatenating all chunks in order"; the signed
    /// and encrypted cases have not been run against a live model.
    ///
    /// Kept details go back only to the endpoint and model id they came
    /// from, and only while the request carries tools. A turn whose
    /// encrypted data was streamed as `[REDACTED]` is not kept.
    ///
    /// Off by default. Set by [`OpenAiCompat::openrouter`].
    #[serde(default)]
    pub replays_reasoning_details: bool,
    /// OpenAI Responses / Azure OpenAI: ask for the model's encrypted
    /// reasoning (`include: ["reasoning.encrypted_content"]`) and send it back
    /// on later requests, paired with the output items it led to, so a
    /// reasoning model keeps its chain of thought across tool calls. Only for
    /// a reasoning model (`ModelConfig::reasoning`, or a reasoning effort
    /// sent), and only to the API that produced it.
    ///
    /// **Off by default, and not yet verified against the live API** — it is
    /// checked against recorded request shapes only. With it off, reasoning
    /// is dropped between turns, as before 0.25. Turn it on with
    /// [`ModelConfig::with_encrypted_reasoning`]. Read only by the Responses
    /// and Azure providers.
    #[serde(default)]
    pub encrypted_reasoning: bool,
    /// Responses API only: keep each reasoning output item whole, as the
    /// server sent it — its plain `content` / `summary`, a `signature`, any
    /// `encrypted_content` — and send it back in place on later requests.
    /// For an endpoint that expects reasoning items echoed and returns them
    /// without `encrypted_content` (some gateways' Responses APIs).
    ///
    /// Off by default, and not yet verified against a live endpoint. An
    /// item is sent back only to the endpoint and model that produced it:
    /// after a model switch, or with this off, it stays out of the request.
    /// Separate from [`encrypted_reasoning`](Self::encrypted_reasoning),
    /// which asks OpenAI for encrypted reasoning and replays only that;
    /// this asks the server for nothing. With it on, each reasoning item is
    /// part of every later request, so requests grow with the reasoning.
    ///
    /// Things to know:
    /// - "The endpoint" is the base URL's scheme, host, port and path;
    ///   "the model" is the id as written. Change either and the reasoning
    ///   stored so far is no longer sent (each skip is a `debug!` line).
    /// - With both settings on, `include` is still sent but only whole
    ///   items are replayed.
    /// - Not for OpenAI's or Azure's own API: there a reasoning item is
    ///   kept even when the item after it came without an id, which OpenAI
    ///   rejects on every later request. Use `encrypted_reasoning` there.
    /// - "As the server sent it" has two exceptions: `type` is always
    ///   `reasoning`, and fields named `call_ids`, `message_id` or
    ///   `yoagent_origin` are this crate's and are not sent back.
    /// - History written with this on should not be replayed by a yoagent
    ///   from before this setting existed with `encrypted_reasoning` on: it
    ///   does not know the origin mark and would send a gateway's item to
    ///   OpenAI.
    ///
    /// Set it with
    /// [`ModelConfig::with_reasoning_item_replay`](crate::provider::ModelConfig::with_reasoning_item_replay).
    #[serde(default)]
    pub replays_reasoning_items: bool,
    /// The highest reasoning-effort rung the model accepts; see
    /// [`ReasoningEffortCeiling`]. Defaults to `High`.
    ///
    /// Read by the Chat Completions provider (when
    /// [`supports_reasoning_effort`](Self::supports_reasoning_effort) is set)
    /// **and** by the OpenAI Responses and Azure OpenAI providers, which take
    /// it from `ModelConfig::compat` and otherwise read only
    /// [`encrypted_reasoning`](Self::encrypted_reasoning) and
    /// [`replays_reasoning_items`](Self::replays_reasoning_items). Not
    /// read on the DeepSeek ladder
    /// ([`supports_thinking_control`](Self::supports_thinking_control)), which
    /// has its own `low`/`high`/`max` mapping.
    #[serde(default)]
    pub max_reasoning_effort: ReasoningEffortCeiling,
}

impl Default for OpenAiCompat {
    fn default() -> Self {
        Self {
            supports_store: false,
            supports_developer_role: false,
            supports_reasoning_effort: false,
            supports_thinking_control: false,
            supports_usage_in_streaming: true,
            max_tokens_field: MaxTokensField::MaxTokens,
            requires_tool_result_name: false,
            requires_assistant_after_tool_result: false,
            thinking_format: ThinkingFormat::OpenAi,
            supports_prompt_cache_key: false,
            replays_reasoning_content: false,
            replays_reasoning_details: false,
            encrypted_reasoning: false,
            replays_reasoning_items: false,
            max_reasoning_effort: ReasoningEffortCeiling::High,
        }
    }
}

/// One `tracing::warn!` per distinct clamp (requested level, rung sent) per
/// model id per process.
///
/// Once rather than per request: the clamp is a property of the config, so it
/// recurs on every turn of every run, and a per-request warning would flood an
/// agent's log with the same line. Keyed by model id as well as clamp kind, so
/// a second model hitting the same clamp still reports it, and the message
/// names the model whose config needs the change.
///
/// `setting` names the config field(s) that declare the ladder, for the
/// message. `family` is [`OPENAI_CLAMPS`] or [`ANTHROPIC_CLAMPS`]: each keeps
/// its own once-per-model record, so one model id used on both protocols
/// still gets the warning that names the setting of each.
fn warn_effort_clamp(
    model: &str,
    level: ThinkingLevel,
    sent: &'static str,
    setting: &str,
    family: usize,
) {
    let Some(slot) = effort_clamp_slot(level, sent) else {
        return;
    };
    if first_effort_clamp(model, family + slot) {
        tracing::warn!(
            model,
            requested = ?level,
            sent,
            "reasoning effort for model {model} clamped to what the model's config declares \
             ({setting}); change it on the ModelConfig if the model accepts a higher rung. \
             Logged once per model and clamp."
        );
    }
}

/// First slot of the OpenAI ceiling's clamps in [`first_effort_clamp`].
const OPENAI_CLAMPS: usize = 0;
/// First slot of the Anthropic effort flags' clamps: after the three kinds
/// [`effort_clamp_slot`] knows.
const ANTHROPIC_CLAMPS: usize = 3;

/// Records clamp `slot` for `model`; true the first time that pair is seen in
/// this process. A per-model bitmask of the three clamp kinds, per family
/// ([`OPENAI_CLAMPS`], [`ANTHROPIC_CLAMPS`]): the lookup
/// borrows the id, so only a model's first clamp allocates, and the path runs
/// only when a request actually clamps.
fn first_effort_clamp(model: &str, slot: usize) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static WARNED: OnceLock<Mutex<HashMap<String, u8>>> = OnceLock::new();
    let bit = 1u8 << slot;
    // A poisoned lock only means another thread panicked mid-update; the map
    // is still a valid set of flags.
    let mut warned = WARNED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match warned.get_mut(model) {
        Some(mask) if *mask & bit != 0 => false,
        Some(mask) => {
            *mask |= bit;
            true
        }
        None => {
            warned.insert(model.to_string(), bit);
            true
        }
    }
}

/// Whether this is the first time `(provider, id)` is warned about by
/// [`ModelConfig::warn_if_default_limits`] in this process.
fn first_default_limits(provider: &str, id: &str) -> bool {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static WARNED: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
    WARNED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((provider.to_owned(), id.to_owned()))
}

/// Which clamp `level` → `sent` is, if it is one. Separate from the logging so
/// the detection is testable without a process-global subscriber.
fn effort_clamp_slot(level: ThinkingLevel, sent: &str) -> Option<usize> {
    match (level, sent) {
        (ThinkingLevel::XHigh, "high") => Some(0),
        (ThinkingLevel::Max, "high") => Some(1),
        (ThinkingLevel::Max, "xhigh") => Some(2),
        _ => None,
    }
}

impl OpenAiCompat {
    /// The `reasoning.effort` string a Responses or Azure OpenAI request
    /// with `level` carries under these flags, or `None` when it carries
    /// none ([`ThinkingLevel::Off`]). For Chat Completions, which sends no
    /// effort without [`supports_reasoning_effort`](Self::supports_reasoning_effort),
    /// ask [`chat_effort`](Self::chat_effort).
    ///
    /// `Off` omits the effort, so the model runs at its own default — on
    /// OpenAI's reasoning models that is `medium`, not "no reasoning". This
    /// crate never sends `none`: several models reject it with HTTP 400 (GPT-6
    /// Astra, gpt-5, the o-series). `XHigh`/`Max` are capped at
    /// [`max_reasoning_effort`](Self::max_reasoning_effort): a level above
    /// the ceiling is sent as the ceiling.
    ///
    /// Pure: it says what the request builders send, without their one-time
    /// warning, so a host can tell a clamp before sending —
    /// `responses_effort(ThinkingLevel::XHigh)` is not `"xhigh"`, or
    /// `responses_effort(ThinkingLevel::Max)` is not `"max"`. (`Minimal` is
    /// sent as `low` everywhere; that is the mapping, not a clamp.)
    ///
    /// Which method to ask follows [`ModelConfig::api`]: this one for
    /// `OpenAiResponses` and `AzureOpenAiResponses`,
    /// [`chat_effort`](Self::chat_effort) for `OpenAiCompletions`. A
    /// [`ModelConfig`] whose `compat` is `None` — what
    /// [`ModelConfig::openai_responses`] builds — is sent with
    /// `OpenAiCompat::default()`: ask that.
    ///
    /// ```
    /// use yoagent::provider::ModelConfig;
    /// use yoagent::ThinkingLevel;
    ///
    /// // No compat: the default ceiling, `high`.
    /// let config = ModelConfig::openai_responses("gpt-5.4", "GPT-5.4");
    /// let compat = config.compat.clone().unwrap_or_default();
    /// assert_eq!(compat.responses_effort(ThinkingLevel::Max), Some("high"));
    /// // GPT-6 Astra is declared with a `max` ceiling.
    /// let compat = ModelConfig::gpt_6_astra().compat.unwrap_or_default();
    /// assert_eq!(compat.responses_effort(ThinkingLevel::XHigh), Some("xhigh"));
    /// assert_eq!(compat.responses_effort(ThinkingLevel::Max), Some("max"));
    /// ```
    pub fn responses_effort(&self, level: ThinkingLevel) -> Option<&'static str> {
        use ReasoningEffortCeiling as Ceiling;
        Some(match level {
            ThinkingLevel::Off => return None,
            ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::XHigh if self.max_reasoning_effort >= Ceiling::XHigh => "xhigh",
            ThinkingLevel::XHigh => "high",
            ThinkingLevel::Max => match self.max_reasoning_effort {
                Ceiling::Max => "max",
                Ceiling::XHigh => "xhigh",
                Ceiling::High => "high",
            },
        })
    }

    /// The `reasoning_effort` string a Chat Completions request with `level`
    /// carries under these flags, or `None` when it carries none:
    /// [`ThinkingLevel::Off`], or a config without
    /// [`supports_reasoning_effort`](Self::supports_reasoning_effort).
    ///
    /// Two ladders. With
    /// [`supports_thinking_control`](Self::supports_thinking_control)
    /// (DeepSeek-style; this crate sends `low`/`medium`/`high`/`max`),
    /// `XHigh` is sent as `high` — DeepSeek's own documented mapping of a
    /// requested `xhigh`, so it never selects the most expensive rung
    /// unasked — and only `Max` sends `max`;
    /// [`max_reasoning_effort`](Self::max_reasoning_effort) is not consulted,
    /// and that `XHigh` → `high` is not logged as a clamp. Otherwise it is
    /// the ceiling ladder of [`responses_effort`](Self::responses_effort).
    ///
    /// Pure, like `responses_effort`: no warning, so a host can ask before
    /// sending. For a config whose [`ModelConfig::api`] is `OpenAiResponses`
    /// or `AzureOpenAiResponses`, ask `responses_effort` instead.
    ///
    /// ```
    /// use yoagent::provider::{ModelConfig, OpenAiCompat};
    /// use yoagent::ThinkingLevel;
    ///
    /// // GPT-5.5 (Chat Completions) is declared with an `xhigh` ceiling.
    /// let compat = ModelConfig::gpt_5_5().compat.unwrap_or_default();
    /// assert_eq!(compat.chat_effort(ThinkingLevel::XHigh), Some("xhigh"));
    /// assert_eq!(compat.chat_effort(ThinkingLevel::Max), Some("xhigh"));
    ///
    /// assert_eq!(OpenAiCompat::deepseek().chat_effort(ThinkingLevel::XHigh), Some("high"));
    /// assert_eq!(OpenAiCompat::deepseek().chat_effort(ThinkingLevel::Max), Some("max"));
    /// // No `supports_reasoning_effort`: nothing is sent.
    /// assert_eq!(OpenAiCompat::groq().chat_effort(ThinkingLevel::High), None);
    /// ```
    pub fn chat_effort(&self, level: ThinkingLevel) -> Option<&'static str> {
        if !self.supports_reasoning_effort {
            return None;
        }
        if !self.supports_thinking_control {
            return self.responses_effort(level);
        }
        Some(match level {
            // `Off` is sent as `thinking: disabled`, not as an effort.
            ThinkingLevel::Off => return None,
            ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High | ThinkingLevel::XHigh => "high",
            ThinkingLevel::Max => "max",
        })
    }

    /// [`responses_effort`](Self::responses_effort), with the one-time
    /// `tracing::warn!` per `model` id and clamp, so a downgrade is never
    /// completely silent. What the Responses and Azure builders call.
    pub(crate) fn openai_reasoning_effort(
        &self,
        model: &str,
        level: ThinkingLevel,
    ) -> Option<&'static str> {
        let effort = self.responses_effort(level)?;
        warn_effort_clamp(
            model,
            level,
            effort,
            "OpenAiCompat::max_reasoning_effort",
            OPENAI_CLAMPS,
        );
        Some(effort)
    }

    /// [`chat_effort`](Self::chat_effort), with the same warning for a level
    /// clamped by the ceiling. What the Chat Completions builder calls. The
    /// DeepSeek-style ladder does not warn: `XHigh` → `high` there is the
    /// provider's own mapping, not this config's ceiling.
    pub(crate) fn chat_reasoning_effort(
        &self,
        model: &str,
        level: ThinkingLevel,
    ) -> Option<&'static str> {
        let effort = self.chat_effort(level)?;
        if !self.supports_thinking_control {
            warn_effort_clamp(
                model,
                level,
                effort,
                "OpenAiCompat::max_reasoning_effort",
                OPENAI_CLAMPS,
            );
        }
        Some(effort)
    }

    /// Compat flags for native OpenAI.
    pub fn openai() -> Self {
        Self {
            supports_store: true,
            supports_developer_role: true,
            supports_reasoning_effort: true,
            supports_usage_in_streaming: true,
            max_tokens_field: MaxTokensField::MaxCompletionTokens,
            supports_prompt_cache_key: true,
            ..Default::default()
        }
    }

    /// Compat flags for the Meta Model API (Muse Spark).
    ///
    /// OpenAI-compatible chat completions. Meta documents `reasoning_effort`
    /// (default `medium` server-side) and streamed usage via
    /// `stream_options.include_usage`; `max_tokens` is deprecated in favor of
    /// `max_completion_tokens`.
    pub fn meta() -> Self {
        Self {
            supports_reasoning_effort: true,
            supports_usage_in_streaming: true,
            max_tokens_field: MaxTokensField::MaxCompletionTokens,
            ..Default::default()
        }
    }

    /// Compat flags for xAI (Grok).
    ///
    /// xAI documents `reasoning_effort` on Chat Completions ("the supported
    /// values and the default depend on the model";
    /// <https://docs.x.ai/developers/rest-api-reference/inference/chat-completions>).
    /// On grok-4.5/4.6/4.7 it takes `low`/`medium`/`high`, plus `xhigh` on 4.6
    /// and later; it defaults to `high`, and reasoning cannot be disabled
    /// (<https://docs.x.ai/developers/model-capabilities/text/reasoning>). So [`ThinkingLevel::Off`]
    /// sends no `reasoning_effort` and leaves the model at its default `high`
    /// — it does not turn reasoning off.
    ///
    /// The effort ceiling is [`ReasoningEffortCeiling::XHigh`] for every Grok
    /// model, not just 4.6+: xAI documents that on "models that do not
    /// support it, such as grok-4.5, requests with "xhigh" are treated as
    /// "high"" — rounded, not rejected — so `ThinkingLevel::XHigh` and `Max`
    /// send `xhigh`, and older models simply run at `high`.
    ///
    /// [`ThinkingLevel::Off`]: crate::types::ThinkingLevel::Off
    pub fn xai() -> Self {
        Self {
            supports_reasoning_effort: true,
            supports_usage_in_streaming: true,
            thinking_format: ThinkingFormat::Xai,
            max_reasoning_effort: ReasoningEffortCeiling::XHigh,
            ..Default::default()
        }
    }

    /// Compat flags for Groq.
    pub fn groq() -> Self {
        Self {
            supports_usage_in_streaming: true,
            ..Default::default()
        }
    }

    /// Compat flags for Cerebras.
    pub fn cerebras() -> Self {
        Self::default()
    }

    /// Compat flags for OpenRouter.
    ///
    /// A [`ThinkingLevel`] is sent as `reasoning_effort`, up to `max`:
    /// OpenRouter's API reference lists every rung this crate sends. What a
    /// routed model without a rung does with it is not documented; for one
    /// that answers `xhigh` or `max` with an error, lower
    /// [`max_reasoning_effort`](Self::max_reasoning_effort). `Off` sends
    /// nothing, as for every preset.
    ///
    /// On requests that carry tools, earlier turns' reasoning is sent back:
    /// plain reasoning text as `reasoning_content` (OpenRouter reads it as
    /// `reasoning`), and a turn whose `reasoning_details` held signed,
    /// summarized or encrypted blocks as those blocks, unmodified
    /// ([`replays_reasoning_details`](Self::replays_reasoning_details)).
    /// Without tools nothing is added.
    pub fn openrouter() -> Self {
        Self {
            supports_usage_in_streaming: true,
            max_tokens_field: MaxTokensField::MaxCompletionTokens,
            supports_reasoning_effort: true,
            max_reasoning_effort: ReasoningEffortCeiling::Max,
            replays_reasoning_content: true,
            replays_reasoning_details: true,
            ..Default::default()
        }
    }

    /// Compat flags for Mistral.
    pub fn mistral() -> Self {
        Self {
            supports_usage_in_streaming: true,
            max_tokens_field: MaxTokensField::MaxTokens,
            ..Default::default()
        }
    }

    /// Compat flags for DeepSeek.
    pub fn deepseek() -> Self {
        Self {
            supports_reasoning_effort: true,
            supports_thinking_control: true,
            supports_usage_in_streaming: true,
            max_tokens_field: MaxTokensField::MaxTokens,
            replays_reasoning_content: true,
            ..Default::default()
        }
    }

    /// Compat flags for Z.ai (Zhipu AI).
    pub fn zai() -> Self {
        Self {
            supports_usage_in_streaming: true,
            ..Default::default()
        }
    }

    /// Compat flags for MiniMax.
    pub fn minimax() -> Self {
        Self {
            supports_usage_in_streaming: true,
            ..Default::default()
        }
    }

    /// Compat flags for Qwen / DashScope.
    pub fn qwen() -> Self {
        Self {
            supports_usage_in_streaming: true,
            max_tokens_field: MaxTokensField::MaxTokens,
            thinking_format: ThinkingFormat::Qwen,
            ..Default::default()
        }
    }

    /// Compat flags for Ollama's OpenAI-compatible API.
    pub fn ollama() -> Self {
        Self {
            requires_assistant_after_tool_result: true,
            ..Default::default()
        }
    }
}

/// Quirk flags for the Anthropic Messages protocol (only for AnthropicMessages).
///
/// When `ModelConfig.anthropic` is `None`, providers use `AnthropicCompat::default()`,
/// which targets the current model generation (Claude 4.6+ / Fable 5).
///
/// Marked `#[non_exhaustive]`, like [`OpenAiCompat`]: construct from
/// [`Default::default`] or [`AnthropicCompat::legacy`] and adjust fields.
/// The struct carries `#[serde(default)]`, so persisted configs keep
/// deserializing when a flag is added.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct AnthropicCompat {
    /// Use adaptive thinking (`thinking: {"type": "adaptive"}` plus
    /// `output_config.effort`). Required by Claude Fable 5/5.1, Opus 5.5,
    /// Opus 5, Opus 4.7/4.8, Sonnet 5/5.5 and Haiku 5.5; recommended on Opus
    /// 4.6 / Sonnet 4.6. Set to `false` for pre-4.6 models, which only accept
    /// `{"type": "enabled", "budget_tokens": N}`.
    ///
    /// `ThinkingLevel::Off` omits the `thinking` field rather than sending
    /// `{"type": "disabled"}`. That disables thinking only on models that
    /// think on request: Opus 5.5, Fable 5.1 and Sonnet 5.5 always think (at
    /// their default effort, `medium`, `high` and `high` respectively), and
    /// Opus 5 and Haiku 5.5 think whenever the field is absent (Haiku 5.5 at
    /// `medium`).
    pub adaptive_thinking: bool,
    /// Send the API key as `Authorization: Bearer {key}` instead of the
    /// Anthropic-native `x-api-key` header. Needed for OpenAI-style gateways
    /// that speak the Anthropic Messages protocol (e.g. OpenCode Zen/Go).
    pub bearer_auth: bool,
    /// Enforce [`Agent::prompt_structured`](crate::Agent::prompt_structured)
    /// schemas with the API's native JSON outputs
    /// (`output_config.format = {"type": "json_schema", "schema": ...}`)
    /// instead of forcing a synthetic tool call.
    ///
    /// Required on models that reject forced `tool_choice` (`any` / `tool`)
    /// with a 400 — Claude Fable 5.1 and Opus 5.5 — and supported by Fable 5,
    /// Opus 4.5–5.5, Sonnet 4.5/4.6/5/5.5 and Haiku 4.5/5.5 on the Claude API. The
    /// Claude presets for those models set it. Unlike tool-forcing it leaves
    /// thinking on and tool choice at `auto`, so regular tools stay callable.
    ///
    /// The API compiles the schema into a grammar and rejects some JSON
    /// Schema features: objects need `"additionalProperties": false`, and
    /// numeric and length constraints (`minimum`, `maxLength`, …) are
    /// unsupported, much as in OpenAI's strict mode.
    ///
    /// Off by default: gateways and older models may not accept
    /// `output_config.format`, while tool-forcing works wherever forced tool
    /// choice does.
    pub native_structured_output: bool,
    /// The model takes `output_config.effort: "xhigh"`. When `false`,
    /// [`ThinkingLevel::XHigh`] is sent as `high`.
    ///
    /// Per Anthropic's effort guide (read 2026-12-24): "Claude 4.7 and later
    /// models support both levels" (`xhigh` and `max`); Opus 4.6, Sonnet 4.6
    /// and Mythos Preview take `max` but not `xhigh`. The ladder is not a
    /// simple ceiling, hence two flags. A model sent a level it lacks rejects
    /// the request.
    ///
    /// `true` by default, and for a persisted config without the field — the
    /// behaviour before the flag existed, so a config for a 4.6 model stored
    /// by an earlier version keeps sending `xhigh` until it is built again.
    /// [`for_claude_id`](Self::for_claude_id) infers both flags; a clamp is
    /// logged once per model and clamp with `tracing::warn!`, and
    /// [`effort`](Self::effort) answers what a level becomes.
    ///
    /// Read only with [`adaptive_thinking`](Self::adaptive_thinking):
    /// budget-based thinking sends no effort, whatever the two flags say.
    pub supports_xhigh_effort: bool,
    /// The model takes `output_config.effort: "max"`. When `false`,
    /// [`ThinkingLevel::Max`] is sent as `xhigh`, or as `high` when
    /// [`supports_xhigh_effort`](Self::supports_xhigh_effort) is off too.
    /// `true` by default; see that field.
    pub supports_max_effort: bool,
}

impl Default for AnthropicCompat {
    fn default() -> Self {
        Self {
            adaptive_thinking: true,
            bearer_auth: false,
            native_structured_output: false,
            supports_xhigh_effort: true,
            supports_max_effort: true,
        }
    }
}

impl AnthropicCompat {
    /// Compat flags for pre-4.6 Claude models (budget-based extended
    /// thinking). Those models have neither `xhigh` nor `max`, so both effort
    /// flags are off — unread while thinking is budget-based.
    pub fn legacy() -> Self {
        Self {
            adaptive_thinking: false,
            supports_xhigh_effort: false,
            supports_max_effort: false,
            ..Self::default()
        }
    }

    /// Set [`native_structured_output`](Self::native_structured_output).
    pub fn with_native_structured_output(mut self, on: bool) -> Self {
        self.native_structured_output = on;
        self
    }

    /// Set [`bearer_auth`](Self::bearer_auth).
    pub fn with_bearer_auth(mut self, on: bool) -> Self {
        self.bearer_auth = on;
        self
    }

    /// Set [`supports_xhigh_effort`](Self::supports_xhigh_effort).
    pub fn with_xhigh_effort(mut self, on: bool) -> Self {
        self.supports_xhigh_effort = on;
        self
    }

    /// Set [`supports_max_effort`](Self::supports_max_effort).
    pub fn with_max_effort(mut self, on: bool) -> Self {
        self.supports_max_effort = on;
        self
    }

    /// The `output_config.effort` string a request with `level` carries
    /// under these flags, or `None` when it carries none:
    /// [`ThinkingLevel::Off`], or budget-based thinking
    /// ([`adaptive_thinking`](Self::adaptive_thinking) off). (A structured
    /// output request that forces a tool call sends no thinking and no effort
    /// either; this does not know about the request.)
    ///
    /// A level the model lacks is sent as the nearest one **below** it that
    /// the model takes, never a higher one: `XHigh` without `xhigh` is
    /// `high` even on a model that takes `max`. So a host can tell a clamp
    /// before sending: `effort(ThinkingLevel::XHigh)` is not `"xhigh"`, or
    /// `effort(ThinkingLevel::Max)` is not `"max"`. (`Minimal` is sent as
    /// `low` on every model; that is the mapping, not a clamp.)
    ///
    /// ```
    /// use yoagent::provider::AnthropicCompat;
    /// use yoagent::ThinkingLevel;
    ///
    /// let opus_4_6 = AnthropicCompat::for_claude_id("claude-opus-4-6");
    /// assert_eq!(opus_4_6.effort(ThinkingLevel::XHigh), Some("high"));
    /// assert_eq!(opus_4_6.effort(ThinkingLevel::Max), Some("max"));
    /// ```
    pub fn effort(&self, level: ThinkingLevel) -> Option<&'static str> {
        if !self.adaptive_thinking {
            return None;
        }
        Some(match level {
            ThinkingLevel::Off => return None,
            ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::XHigh if self.supports_xhigh_effort => "xhigh",
            ThinkingLevel::XHigh => "high",
            ThinkingLevel::Max if self.supports_max_effort => "max",
            ThinkingLevel::Max if self.supports_xhigh_effort => "xhigh",
            ThinkingLevel::Max => "high",
        })
    }

    /// [`effort`](Self::effort), with the one-time warning when `level` was
    /// clamped. What the request builder calls.
    pub(crate) fn effort_or_warn(&self, model: &str, level: ThinkingLevel) -> Option<&'static str> {
        let effort = self.effort(level)?;
        // The flag(s) behind this clamp. `XHigh` on a model that takes `max`
        // is the common one (Claude 4.6), and has a way up worth naming.
        let setting = match (level, effort) {
            (ThinkingLevel::XHigh, _) if self.supports_max_effort => {
                "AnthropicCompat::supports_xhigh_effort is off; ThinkingLevel::Max is sent as `max`"
            }
            (ThinkingLevel::XHigh, _) => "AnthropicCompat::supports_xhigh_effort is off",
            (ThinkingLevel::Max, "xhigh") => "AnthropicCompat::supports_max_effort is off",
            _ => "AnthropicCompat::supports_xhigh_effort and supports_max_effort are off",
        };
        warn_effort_clamp(model, level, effort, setting, ANTHROPIC_CLAMPS);
        Some(effort)
    }

    /// Compat flags inferred from a Claude model id, for configs built from
    /// a bare id rather than a preset: [`ModelConfig::anthropic`] and the
    /// OpenCode gateways.
    ///
    /// - Thinking: models before 4.6 (Claude 3.x, 4, 4.1, and Sonnet/Opus/
    ///   Haiku 4.5) accept only budget-based extended thinking and reject
    ///   `type: "adaptive"` with a 400, so they get [`legacy`](Self::legacy);
    ///   4.6 and later get adaptive thinking.
    /// - Structured outputs: `output_config.format` is supported from 4.5
    ///   onwards (Haiku 4.5, Sonnet/Opus 4.5+, Fable 5+), so those ids turn on
    ///   [`native_structured_output`](Self::native_structured_output) — needed
    ///   for Fable 5.1 and Opus 5.5, which reject forced tool choice.
    /// - Effort levels: `xhigh` from 4.7, `max` from 4.6 (so Opus 4.6 and
    ///   Sonnet 4.6 take `max` but not `xhigh`); see
    ///   [`supports_xhigh_effort`](Self::supports_xhigh_effort).
    ///
    /// An id with no recognizable version (a new family name, say) is treated
    /// as current generation: adaptive thinking, native structured outputs,
    /// every effort level — except an id containing `mythos-preview` (any
    /// case, any prefix or suffix), which takes `max` but not `xhigh`.
    ///
    /// The id must start with `claude-`: a versioned one with a vendor prefix
    /// (`anthropic/claude-opus-4-6`, `us.anthropic.claude-…`) has no version
    /// this reads, so it gets the current-generation flags. Strip the prefix
    /// first.
    pub fn for_claude_id(id: &str) -> Self {
        // Before the version: a suffix (`-20260407`) would read as one.
        if id.to_ascii_lowercase().contains("mythos-preview") {
            return Self::default()
                .with_native_structured_output(true)
                .with_xhigh_effort(false);
        }
        match claude_version(id) {
            Some(v) => {
                let base = if v < (4, 6) {
                    Self::legacy()
                } else {
                    Self::default()
                };
                base.with_native_structured_output(v >= (4, 5))
                    .with_xhigh_effort(v >= (4, 7))
                    .with_max_effort(v >= (4, 6))
            }
            None => Self::default().with_native_structured_output(true),
        }
    }
}

/// `(major, minor)` of a Claude model id, in either naming scheme:
/// `claude-{family}-{major}[-{minor}][-{date}]` (`claude-haiku-4-5`,
/// `claude-sonnet-4-20250514`, `claude-opus-4.5`) or the older
/// `claude-{major}[-{minor}]-{family}` (`claude-3-5-sonnet-20241022`).
/// A date suffix is not a version, minor or major (an id with a family name
/// and a date only has none). A version token may carry a suffix
/// after its digits — a context-window tag (`claude-opus-4-6[1m]`), a Vertex
/// date (`claude-sonnet-4-5@20250929`), a Bedrock revision
/// (`claude-opus-4-6-v1:0`) — so each token is read by its leading digits; a
/// suffix on the major ends the version there. `None` when no version is
/// found.
fn claude_version(id: &str) -> Option<(u32, u32)> {
    /// The token's leading ASCII digits and whether anything follows them.
    fn leading_digits(token: &str) -> Option<(&str, bool)> {
        let end = token
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(token.len());
        (end > 0).then(|| (&token[..end], end < token.len()))
    }
    let lower = id.to_ascii_lowercase();
    let rest = lower.strip_prefix("claude-")?;
    let mut tokens = rest
        .split(['-', '.'])
        .skip_while(|t| leading_digits(t).is_none());
    let (major, major_suffixed) = leading_digits(tokens.next()?)?;
    // An 8-digit date is not a version: `claude-mythos-preview-20260407` has
    // none.
    if major.len() > 2 {
        return None;
    }
    let major: u32 = major.parse().ok()?;
    let minor = if major_suffixed {
        0
    } else {
        tokens
            .next()
            .and_then(leading_digits)
            // An 8-digit date (`-20250514`) is not a minor version.
            .filter(|(digits, _)| digits.len() <= 2)
            .and_then(|(digits, _)| digits.parse().ok())
            .unwrap_or(0)
    };
    Some((major, minor))
}

/// Geography prefixes of Bedrock's cross-Region inference profiles, before
/// `anthropic.`: `global` and the geographies AWS documents (`us`, `eu`,
/// `apac`, `in` in its geographic cross-Region inference guide; `us-gov`,
/// `jp`, `au`, `ca` in the Claude model cards' profile ids).
const BEDROCK_PROFILE_PREFIXES: &[&str] = &[
    "global", "us", "us-gov", "eu", "apac", "jp", "au", "ca", "in",
];

/// Bedrock model ids (after `anthropic.`) of the Claude models with a preset
/// or with bundled limits, with the Anthropic id, per AWS's model
/// cards (`docs.aws.amazon.com/bedrock/latest/userguide/model-card-anthropic-*`)
/// and Anthropic's Bedrock page. Haiku 4.5 and Opus 4.5 carry a date and
/// `-v1:0`, Opus 4.6 a bare `-v1` (the last id with that suffix); the rest
/// are the Anthropic id.
const BEDROCK_CLAUDE_IDS: &[(&str, &str)] = &[
    ("claude-fable-5-2", "claude-fable-5-2"),
    ("claude-fable-5-1", "claude-fable-5-1"),
    ("claude-fable-5", "claude-fable-5"),
    ("claude-opus-5-5", "claude-opus-5-5"),
    ("claude-opus-5", "claude-opus-5"),
    ("claude-opus-4-8", "claude-opus-4-8"),
    // No named preset: built from the bundled limits.
    ("claude-opus-4-7", "claude-opus-4-7"),
    ("claude-opus-4-6-v1", "claude-opus-4-6"),
    ("claude-opus-4-5-20251101-v1:0", "claude-opus-4-5"),
    ("claude-sonnet-5-5", "claude-sonnet-5-5"),
    ("claude-sonnet-5", "claude-sonnet-5"),
    ("claude-sonnet-4-6", "claude-sonnet-4-6"),
    ("claude-haiku-5-5", "claude-haiku-5-5"),
    ("claude-haiku-4-5-20251001-v1:0", "claude-haiku-4-5"),
];

/// The endpoint a Bedrock preset starts with; callers set their own Region.
const BEDROCK_PRESET_BASE_URL: &str = "https://bedrock-runtime.us-east-1.amazonaws.com";

/// OpenRouter's Chat Completions base URL.
const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// OpenRouter vendor prefixes (as its `/api/v1/models` listing spells them)
/// of the providers with presets whose ids OpenRouter serves.
const OPENROUTER_VENDORS: &[(&str, &str)] = &[
    ("anthropic", "anthropic"),
    ("openai", "openai"),
    ("google", "google"),
    ("x-ai", "xai"),
    ("z-ai", "zai"),
    ("qwen", "qwen"),
    ("deepseek", "deepseek"),
];

/// The most output tokens asked of OpenRouter for a vendor model that has
/// limits but no named preset: the cap of the presets' own rule
/// (`config_limits`). A named preset keeps its own figure.
const OPENROUTER_MAX_TOKENS: u32 = 64_000;

/// OpenRouter ids whose limits are a vendor model's under another id, as
/// `(OpenRouter id, vendor's id)` (its `/api/v1/models` listing, checked
/// 2026-12-15). DeepSeek calls V4.1 Flash `deepseek-flash`. OpenRouter's
/// `deepseek/deepseek-v4-flash` is the older V4 Flash, a model of its own
/// there with the same limits (DeepSeek itself lists no `deepseek-v4-flash`
/// any more and answers that id with V4.1 Flash). Only the limits are
/// taken: each row must have the same ones on both sides.
const OPENROUTER_SPELLINGS: &[(&str, &str)] = &[
    ("deepseek/deepseek-v4.1-flash", "deepseek-flash"),
    ("deepseek/deepseek-v4-flash", "deepseek-flash"),
];

/// `vendor/id`s whose preset OpenRouter does not serve under that id (its
/// `/api/v1/models` listing, checked 2026-11-03): OpenRouter lists Qwen3.8
/// Max only as dated snapshots (`qwen/qwen3.8-max-0902`, `-20260902`) and
/// `-prime`, so the bare id would build a config for a model it rejects.
/// It lists DeepSeek's V4.1 Flash as `deepseek/deepseek-v4.1-flash`, never
/// under DeepSeek's own id `deepseek-flash` (checked 2026-12-15; see
/// `OPENROUTER_SPELLINGS`).
const OPENROUTER_UNLISTED: &[&str] = &["qwen/qwen3.8-max", "deepseek/deepseek-flash"];

/// A config's `(context_window, max_tokens)` from a model's
/// `(context_window, max_output)` (the bundled limits, or a price table's):
/// `max_tokens` is half
/// the model's most output, at most 64,000 — the presets' rule — but never
/// below the provider's own default (`default_max_tokens`) unless that
/// exceeds the model's most output.
fn config_limits((context_window, max_output): (u32, u32), default_max_tokens: u32) -> (u32, u32) {
    let rule = (max_output / 2).clamp(1, 64_000);
    (context_window, rule.max(default_max_tokens.min(max_output)))
}

/// OpenRouter's spelling of an Anthropic model id: a trailing
/// `-{major}-{minor}` is written `-{major}.{minor}` (`claude-sonnet-4-6` →
/// `claude-sonnet-4.6`); an id without a minor version is unchanged.
fn openrouter_claude_id(anthropic_id: &str) -> String {
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match anthropic_id.rsplit_once('-') {
        Some((head, minor))
            if is_number(minor) && head.rsplit_once('-').is_some_and(|(_, m)| is_number(m)) =>
        {
            format!("{head}.{minor}")
        }
        _ => anthropic_id.to_owned(),
    }
}

/// Quirk flags for the Gemini protocols (`GoogleGenerativeAi` and
/// `GoogleVertex`).
///
/// When `ModelConfig.google` is `None`, providers use `GoogleCompat::default()`,
/// which infers everything from the model id.
///
/// Marked `#[non_exhaustive]` so flags can be added without a breaking change:
/// start from [`GoogleCompat::default()`] (or a constructor) and assign fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct GoogleCompat {
    /// Which `thinkingConfig` field carries [`ThinkingLevel`].
    ///
    /// - `None` (default): read it from the model id. Gemini 3 and later get
    ///   `thinkingLevel`; Gemini 2.x, and any id the rule cannot read, get
    ///   `thinkingBudget`. See `docs/providers/google.md` for the rule.
    /// - `Some(true)`: always send `thinkingLevel` — for a proxy alias or
    ///   tuned-model name that hides a Gemini 3 model.
    /// - `Some(false)`: always send `thinkingBudget`, which Gemini 3 still
    ///   accepts for backward compatibility.
    ///
    /// Gemini rejects `thinkingLevel` on models before Gemini 3, and rejects a
    /// request that carries both fields, so exactly one is ever sent.
    ///
    /// [`ThinkingLevel::Off`] sends no `thinkingConfig` whichever field is
    /// chosen. On Gemini 3 that does **not** disable thinking: the model runs
    /// at its own default level (3.1 Pro and 3 Flash `HIGH`, 3.5–3.8 Flash
    /// `MEDIUM`, Flash-Lite `MINIMAL`). Use [`ThinkingLevel::Minimal`] to ask for the
    /// least thinking.
    ///
    /// [`ThinkingLevel::Off`]: crate::types::ThinkingLevel::Off
    /// [`ThinkingLevel::Minimal`]: crate::types::ThinkingLevel::Minimal
    pub thinking_level: Option<bool>,
}

impl GoogleCompat {
    /// Always send `thinkingConfig.thinkingLevel`, whatever the model id says.
    pub fn force_thinking_level() -> Self {
        Self {
            thinking_level: Some(true),
        }
    }

    /// Always send `thinkingConfig.thinkingBudget`, whatever the model id says.
    pub fn force_thinking_budget() -> Self {
        Self {
            thinking_level: Some(false),
        }
    }
}

/// The two OpenCode gateways (<https://opencode.ai>).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenCodeGateway {
    /// Pay-per-use gateway (`opencode.ai/zen/v1`).
    Zen,
    /// Subscription gateway for open models (`opencode.ai/zen/go/v1`).
    Go,
}

impl OpenCodeGateway {
    fn provider_name(self) -> &'static str {
        match self {
            Self::Zen => "opencode-zen",
            Self::Go => "opencode-go",
        }
    }

    fn base_url(self) -> &'static str {
        match self {
            Self::Zen => "https://opencode.ai/zen/v1",
            Self::Go => "https://opencode.ai/zen/go/v1",
        }
    }
}

/// `ModelConfig::image_input` when a persisted config has no such field.
fn image_input_default() -> bool {
    true
}

/// `ModelConfig::accepts_sampling_params` for a persisted config without it.
fn accepts_sampling_params_default() -> bool {
    true
}

/// Whether the model `id` takes sampling parameters (`temperature`, `top_p`,
/// `top_k`) as this crate calls it. `false` for:
/// - a Claude id from 4.7 on, which rejects them with a 400 ("Sampling
///   parameters removed" in Anthropic's Opus 5.5 migration guide, for code
///   coming from Opus 4.6 and earlier) — read from where `claude-` starts,
///   so after a `vendor/` prefix or Bedrock's `us.anthropic.`;
/// - a GPT-6 id (`gpt-6…`, after any `vendor/` prefix): OpenAI's
///   latest-model guide says "When reasoning effort is not `none`, remove
///   `temperature`, `top_p`, and `top_logprobs`", no GPT-6 model defaults to
///   `none` (Astra and 6.1 Sol do not support it), and this crate never
///   sends `none` — `ThinkingLevel::Off` sends no effort, leaving the default.
///
/// - a Gemini id from 3.6 on (`gemini-3.6-flash`, `gemini-3.8-flash`, every
///   `gemini-4-…`) and `gemini-3.5-flash-lite`, after any `vendor/` or
///   `models/` prefix. These do not reject them: Google's API reference says
///   of each of the three fields "This field is no longer supported and is
///   silently ignored on Gemini 3.6 Flash and newer models", and its Gemini
///   3.6 notes apply that to "Gemini 3.6 Flash and Gemini 3.5 Flash-Lite …
///   and all future Gemini model releases", with an error promised for later
///   generations. Off, so that the caller is told the value did nothing.
///
/// `true` for anything else, including an id with no Claude version, and the
/// earlier Gemini models (Google only advises leaving their defaults).
pub(crate) fn takes_sampling_params(id: &str) -> bool {
    let whole = id.to_ascii_lowercase();
    let model = whole.rsplit('/').next().unwrap_or(&whole);
    // The Claude name wherever it starts in the id: after `vendor/`, or
    // after Bedrock's `us.anthropic.` (a gateway passes such ids through).
    let claude = whole.find("claude-").map(|at| &whole[at..]);
    !(model.starts_with("gpt-6")
        || matches!(claude.and_then(claude_version), Some(v) if v >= (4, 7))
        || gemini_ignores_sampling_params(model))
}

/// Whether the lower-case Gemini model id `model` is one Google documents as
/// ignoring sampling parameters: version 3.6 or later (`gemini-{major}` or
/// `gemini-{major}.{minor}`, then `-…`), or `gemini-3.5-flash-lite`. An id
/// with no version there (`gemini-flash-latest`, `gemini-embedding-2`) is not.
fn gemini_ignores_sampling_params(model: &str) -> bool {
    let Some(rest) = model.strip_prefix("gemini-") else {
        return false;
    };
    if rest.starts_with("3.5-flash-lite") {
        return true;
    }
    let version = rest.split('-').next().unwrap_or("");
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    match (major.parse::<u32>(), minor.parse::<u32>()) {
        (Ok(major), Ok(minor)) => (major, minor) >= (3, 6),
        _ => false,
    }
}

/// Full model configuration. Knows everything needed to make API calls.
///
/// Marked `#[non_exhaustive]`: fields may be added in minor releases (e.g.
/// the `anthropic` compat flags, slated for 0.9.0). Construct via the
/// `ModelConfig::*` preset constructors — or [`ModelConfig::custom`] for
/// protocols without a preset — and mutate fields to customize. Note that
/// downstream struct literals and functional-record-update
/// (`ModelConfig { .. }`) no longer compile; field mutation is the supported
/// pattern. New fields must carry `#[serde(default)]` so previously
/// persisted configs keep deserializing.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ModelConfig {
    /// Model identifier sent to the API (e.g. "gpt-4o", "claude-sonnet-4-20250514").
    pub id: String,
    /// Human-friendly name.
    pub name: String,
    /// Which API protocol to use.
    pub api: ApiProtocol,
    /// Provider name (e.g. "openai", "anthropic", "xai").
    pub provider: String,
    /// Base URL for API requests (without trailing slash).
    pub base_url: String,
    /// Whether this model supports reasoning/thinking. When `false` and a
    /// `thinking_level` is requested, the [`Agent`](crate::Agent) wrapper
    /// logs a warning; sub-agents and direct `agent_loop` calls do not. The
    /// request is still sent either way — gate behavior stays with the
    /// caller.
    pub reasoning: bool,
    /// Context window size in tokens.
    pub context_window: u32,
    /// Default max output tokens.
    pub max_tokens: u32,
    /// Per-token rates, or `None` when this crate does not know the price.
    ///
    /// **`None` from every constructor until the process installs prices**
    /// (`prices::enable_live`, or its own table — this crate bundles none).
    /// After that, constructors fill it from the process-wide price table
    /// **when the config is built**. The named presets and the
    /// generic first-party constructors ([`anthropic`](Self::anthropic),
    /// [`openai`](Self::openai), [`openai_responses`](Self::openai_responses),
    /// [`google`](Self::google), [`xai`](Self::xai), [`groq`](Self::groq),
    /// [`deepseek`](Self::deepseek), [`mistral`](Self::mistral),
    /// [`zai`](Self::zai), [`minimax`](Self::minimax), [`qwen`](Self::qwen),
    /// [`meta`](Self::meta)) get `Some` for an id the table lists and `None`
    /// otherwise. Gateways and custom endpoints ([`custom`](Self::custom),
    /// [`openai_compat`](Self::openai_compat), [`local`](Self::local),
    /// [`ollama`](Self::ollama), the OpenCode gateways, [`mock`](Self::mock))
    /// are always `None`: what they bill is not the vendor's list price.
    ///
    /// `None` means **unknown**, not free. Before 0.19 this field was a bare
    /// `CostConfig` and unpriced configs held all-zero rates, which read as a
    /// $0 model to anyone who did not know to call `is_configured()`.
    ///
    /// The table is the process-wide resolved one
    /// ([`prices::global`](crate::provider::prices::global)): a user override
    /// ([`install_override`](crate::provider::prices::global::install_override)
    /// or the `YOAGENT_PRICES` file) over a fetched layer
    /// ([`install_fetched`](crate::provider::prices::global::install_fetched),
    /// `prices::enable_live`); empty by default. It is
    /// read when the constructor runs, so
    /// install prices **before** building configs, or call
    /// [`reprice`](Self::reprice) afterwards.
    ///
    /// A value you set on this field wins over every process-wide layer —
    /// only constructors read them — but [`reprice`](Self::reprice) and
    /// [`with_prices`](Self::with_prices) overwrite it.
    ///
    /// `Some` with every rate zero means **free**: a local model, or a free
    /// tier. The built-in accounting
    /// ([`Agent::session_cost_usd`](crate::Agent::session_cost_usd), the
    /// `llm_stream` span's `cost_usd`, `SessionStats::cost_usd`) reports
    /// `Some(0.0)` for it and `None` only for `cost: None`.
    ///
    /// Serde: a missing or `null` `cost` is `None`, and `None` is omitted on
    /// serialize, so older releases still read the output. A `cost` object
    /// with **every rate zero** (tiers included — [`CostConfig::is_configured`]
    /// false) also deserializes to `None`, because that is how every release
    /// before 0.19 persisted "unknown", and reading those as free would report
    /// $0 for models that bill. The trade-off: a free config written by this
    /// release comes back from disk as `None` (unknown), not free. Reapply
    /// `Some(CostConfig::new(0.0, 0.0))` after loading if you persist one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_cost"
    )]
    pub cost: Option<CostConfig>,
    /// Built by a first-party constructor that looks prices up (see
    /// [`reprice`](Self::reprice)). Not persisted: a deserialized config was
    /// not built here, so `reprice` leaves it alone.
    #[serde(skip)]
    list_priced: bool,
    /// The model takes image input (default `true`). Off, every image in the
    /// agent loop's requests is sent as a short text note instead (a
    /// provider's `stream` called directly is unaffected): a text-only model
    /// refuses a request carrying one, and the image stays in the history,
    /// so every later request would fail too. The history keeps the image.
    #[serde(default = "image_input_default")]
    pub image_input: bool,
    /// The model takes sampling parameters (default `true`); `false` means it
    /// takes none in any request this crate sends it. Off, the agent
    /// loop sends no `temperature` (the only one yoagent sets), whatever
    /// `Agent::with_temperature` / `SubAgentTool::with_temperature` say,
    /// logging that at `warn` the first time per model and at `debug` after
    /// (a provider's `stream` called directly is unaffected).
    /// [`anthropic`](Self::anthropic), [`openai`](Self::openai),
    /// [`openai_responses`](Self::openai_responses), [`google`](Self::google)
    /// and the OpenCode gateways turn it off from the id for a model that
    /// rejects one with a 400: a Claude model from 4.7 on, and a GPT-6 model
    /// (it takes one only at reasoning effort `none`; none defaults to that,
    /// and this crate never sends it). They also turn it off for a model
    /// that silently ignores one: Gemini 3.6 and later (Gemini 4 included)
    /// and Gemini 3.5 Flash-Lite, so the dropped value is reported instead of
    /// sent to no effect. So do the presets built on them, including those
    /// [`preset`](Self::preset) builds for `"bedrock"` and `"openrouter"`.
    /// Any other gateway or `custom` config keeps `true` — set it yourself,
    /// with [`takes_sampling_params`](Self::takes_sampling_params) for the
    /// same rule — as do OpenAI's other reasoning models, whose default effort may be
    /// `none`.
    /// It is set from the id when the config is built, not recomputed when
    /// `id` is changed afterwards, and a config persisted before this field
    /// existed loads with `true`: rebuild it, or set the flag. Read it to
    /// tell a user their temperature was dropped.
    #[serde(default = "accepts_sampling_params_default")]
    pub accepts_sampling_params: bool,
    /// Additional headers to send with requests.
    ///
    /// May carry credentials (`Authorization`, `x-api-key`). `Debug` prints
    /// header *names* with redacted values, but `Serialize` is intentionally
    /// lossless so configs round-trip — do not serialize a `ModelConfig` into
    /// logs or telemetry.
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Extra top-level JSON fields for requests built from this config:
    /// gateway-specific options the crate has no setting for (OpenRouter's
    /// `provider` routing object, for example). Empty by default; add one
    /// with [`with_extra_body`](Self::with_extra_body).
    ///
    /// Sent by the Chat Completions, Responses (OpenAI and Azure) and
    /// Anthropic Messages providers. Gemini, Vertex and Bedrock do not send
    /// it, and say so once in a `warn!`. Any other [`StreamProvider`]
    /// (a custom one, the mock) sees the field on the config and sends it
    /// only if it chooses to.
    ///
    /// [`StreamProvider`]: crate::provider::StreamProvider
    ///
    /// **A field the provider writes itself is never taken from here**,
    /// whether or not it wrote it for this request, so a field it leaves out
    /// on purpose (`temperature` for a model that refuses it) cannot come
    /// back this way. Such an entry is not sent, with a `warn!` once per
    /// provider and key for the process. The fields, per provider:
    ///
    /// - Chat Completions: `model`, `stream`, `stream_options`, `messages`,
    ///   `max_tokens`, `max_completion_tokens`, `thinking`, `tools`,
    ///   `prompt_cache_key`, `response_format`, `reasoning_effort`,
    ///   `temperature`; and `n` (the reader would merge several
    ///   completions into one message).
    /// - Responses: `model`, `stream`, `input`, `instructions`,
    ///   `max_output_tokens`, `tools`, `reasoning`, `include`,
    ///   `prompt_cache_key`, `temperature`; and `previous_response_id`,
    ///   `conversation` (the loop already sends the whole history).
    /// - Anthropic Messages: `model`, `max_tokens`, `stream`, `messages`,
    ///   `system`, `tools`, `tool_choice`, `thinking`, `output_config`,
    ///   `temperature`.
    ///
    /// Everything else goes out as given, unchecked: a field the endpoint
    /// does not know may fail the request, and one that changes how the
    /// model answers is yours to get right (on Chat Completions or
    /// Responses, a `tool_choice` that forces a tool on every turn keeps the
    /// run going until its turn limit).
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra_body: serde_json::Map<String, serde_json::Value>,
    /// OpenAI quirk flags. The Chat Completions provider (`OpenAiCompletions`)
    /// reads all of them except [`OpenAiCompat::encrypted_reasoning`] and
    /// [`OpenAiCompat::replays_reasoning_items`]; the OpenAI Responses and
    /// Azure OpenAI providers read only
    /// [`OpenAiCompat::max_reasoning_effort`] (the reasoning-effort ceiling)
    /// and those two, and ignore the rest. `None` means
    /// `OpenAiCompat::default()` on Chat Completions and a `high` ceiling on
    /// Responses/Azure.
    #[serde(default)]
    pub compat: Option<OpenAiCompat>,
    /// Anthropic Messages quirk flags (only for AnthropicMessages protocol).
    /// `None` behaves like `AnthropicCompat::default()` (current generation).
    #[serde(default)]
    pub anthropic: Option<AnthropicCompat>,
    /// Gemini quirk flags (only for the `GoogleGenerativeAi` and
    /// `GoogleVertex` protocols). `None` behaves like
    /// `GoogleCompat::default()`: everything is inferred from the model id.
    ///
    /// Omitted on serialize when `None`, so configs that never set it
    /// serialize exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google: Option<GoogleCompat>,
}

/// `ModelConfig::cost`'s deserializer: an all-zero object is the pre-0.19
/// encoding of "unknown", so it loads as `None` rather than as free.
fn deserialize_cost<'de, D>(deserializer: D) -> Result<Option<CostConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let cost = Option::<CostConfig>::deserialize(deserializer)?;
    Ok(cost.filter(CostConfig::is_configured))
}

/// Redacts header values. Headers routinely carry credentials, and a
/// derived `Debug` would print them into any log line or panic message.
impl std::fmt::Debug for ModelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Vec<&str> = self.headers.keys().map(String::as_str).collect();
        f.debug_struct("ModelConfig")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("api", &self.api)
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("reasoning", &self.reasoning)
            .field("context_window", &self.context_window)
            .field("max_tokens", &self.max_tokens)
            .field("image_input", &self.image_input)
            .field("accepts_sampling_params", &self.accepts_sampling_params)
            .field("header_names", &headers)
            .finish_non_exhaustive()
    }
}

impl ModelConfig {
    /// A minimal config for tests. `provider` is `"mock"`, `cost` is `None`
    /// (unpriced), and `base_url` points at a non-routable host.
    ///
    /// Use it **only** with
    /// [`Agent::from_provider`](crate::Agent::from_provider) /
    /// [`SubAgentTool::from_provider`](crate::SubAgentTool::from_provider) and a
    /// [`MockProvider`](crate::provider::MockProvider): those take the provider
    /// explicitly, so the config's protocol is never consulted.
    ///
    /// **Do not** pass it to
    /// [`Agent::from_config`](crate::Agent::from_config) — that dispatches on
    /// the protocol (here `AnthropicMessages`) and would build the **real**
    /// Anthropic provider pointed at the non-routable `base_url`, so the first
    /// prompt fails with a network error instead of returning a mock response.
    pub fn mock() -> Self {
        Self::custom(
            ApiProtocol::AnthropicMessages,
            "mock",
            "http://mock.invalid",
            "mock",
            "Mock",
        )
    }

    /// Set `cost` from the process-wide price table for this config's
    /// `(provider, id)`: `Some` when the table lists the model, `None`
    /// otherwise. Called by the first-party constructors only — a gateway or
    /// custom endpoint does not bill the vendor's list price.
    ///
    /// Also the model's limits, when a table or this crate's bundled limits
    /// state them (`global::resolved_limits`; the bundled ones apply whether
    /// or not any price is installed): the context window, and `max_tokens`
    /// by [`config_limits`]. A named preset sets its own after this.
    fn priced(self) -> Self {
        debug_assert!(
            super::prices::PRICED_PROVIDERS.contains(&self.provider.as_str()),
            "{} looks prices up but is not in PRICED_PROVIDERS",
            self.provider
        );
        // No model has an empty id: the provider's own defaults, nothing
        // looked up (`has_default_limits` builds these).
        if self.id.is_empty() {
            return Self {
                list_priced: true,
                ..self
            };
        }
        let mut config = self.lookup_price();
        if let Some(limits) = super::prices::global::resolved_limits(&config.provider, &config.id) {
            (config.context_window, config.max_tokens) = config_limits(limits, config.max_tokens);
        }
        config
    }

    fn lookup_price(mut self) -> Self {
        self.cost = super::prices::global::resolved_cost(&self.provider, &self.id);
        self.list_priced = true;
        self
    }

    /// Repeat the constructor's price lookup against the process-wide table
    /// **now** — for a config built before `enable_live`,
    /// [`global::install_override`](super::prices::global::install_override)
    /// or [`global::install_fetched`](super::prices::global::install_fetched).
    ///
    /// Only for configs built by a first-party constructor that looks prices
    /// up ([`anthropic`](Self::anthropic), [`openai`](Self::openai), the
    /// named presets, …) whose `provider` is still one constructors look up
    /// ([`PRICED_PROVIDERS`](super::PRICED_PROVIDERS)): `cost` becomes
    /// exactly what that constructor would set today, **including `None`**
    /// when the model is no longer listed, and **a `cost` you assigned
    /// yourself is replaced**. Any other config — gateways, custom
    /// endpoints, a config deserialized from disk, a first-party config whose
    /// `provider` you changed — is returned unchanged.
    ///
    /// ```
    /// # use yoagent::provider::{ModelConfig, PriceTable};
    /// use yoagent::provider::prices::global;
    /// # global::clear_override(); // ignore a developer's YOAGENT_PRICES
    /// let config = ModelConfig::claude_sonnet_5(); // built before any price is installed
    /// assert!(config.cost.is_none());
    /// let _ = global::install_override(PriceTable::from_json_str(
    ///     r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5": {"input": 1.8, "output": 9.0}}}}"#,
    /// )?);
    /// let config = config.reprice();
    /// assert_eq!(config.cost.unwrap().input_per_million, 1.8);
    /// # global::clear_override();
    /// # Ok::<(), yoagent::provider::PriceError>(())
    /// ```
    pub fn reprice(self) -> Self {
        if self.list_priced && super::prices::PRICED_PROVIDERS.contains(&self.provider.as_str()) {
            self.lookup_price()
        } else {
            self
        }
    }

    /// Whether the model takes images (see
    /// [`image_input`](Self::image_input)). Turn it off for a text-only
    /// model, so images in the conversation reach it as a text note.
    pub fn with_image_input(mut self, on: bool) -> Self {
        self.image_input = on;
        self
    }

    /// Add one top-level field to every request built from this config (see
    /// [`extra_body`](Self::extra_body) for which providers send it and
    /// which fields they keep for themselves). The same key again replaces
    /// the earlier value.
    ///
    /// ```
    /// # use yoagent::provider::{ModelConfig, OpenAiCompat};
    /// let config = ModelConfig::openai_compat(
    ///     "https://gw.example/v1", "some-model", "my-gateway", OpenAiCompat::default())
    ///     .with_extra_body("provider", serde_json::json!({"data_collection": "deny"}));
    /// assert_eq!(config.extra_body["provider"]["data_collection"], "deny");
    /// ```
    pub fn with_extra_body(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.extra_body.insert(key.into(), value);
        self
    }

    /// Whether the model takes sampling parameters (see
    /// [`accepts_sampling_params`](Self::accepts_sampling_params)). Turn it
    /// off for a model that rejects `temperature`, so the loop leaves it out.
    pub fn with_accepts_sampling_params(mut self, on: bool) -> Self {
        self.accepts_sampling_params = on;
        self
    }

    /// Whether the model `id` takes sampling parameters (`temperature`,
    /// `top_p`, `top_k`), by the rule the first-party constructors use for
    /// [`accepts_sampling_params`](Self::accepts_sampling_params): `false`
    /// for a Claude id from 4.7 on and a GPT-6 id (both reject them), and for
    /// a Gemini id from 3.6 on and `gemini-3.5-flash-lite` (which ignore
    /// them); `true` for anything else, including an id it does not
    /// recognise. A `vendor/` prefix is skipped, and so is what comes before
    /// `claude-` (`us.anthropic.claude-opus-5-5-v1:0`). It reads names, not
    /// a model list: an alias with a number after `claude-`
    /// (`my-claude-proxy-8`) is taken for that Claude version.
    ///
    /// [`openai_compat`](Self::openai_compat), [`local`](Self::local),
    /// [`ollama`](Self::ollama) and [`custom`](Self::custom) never apply it:
    /// what a gateway does with a temperature is its own business (some drop
    /// it, some translate it). When yours passes it through to such a model,
    /// apply the rule yourself:
    ///
    /// ```
    /// # use yoagent::provider::{ModelConfig, OpenAiCompat};
    /// let id = "anthropic/claude-opus-5-5";
    /// let config = ModelConfig::openai_compat(
    ///     "https://gateway.example/v1",
    ///     id,
    ///     "my-gateway",
    ///     OpenAiCompat::default(),
    /// )
    /// .with_accepts_sampling_params(ModelConfig::takes_sampling_params(id));
    /// assert!(!config.accepts_sampling_params);
    /// assert!(ModelConfig::takes_sampling_params("claude-haiku-4-5"));
    /// ```
    pub fn takes_sampling_params(id: &str) -> bool {
        takes_sampling_params(id)
    }

    /// Turn [`OpenAiCompat::replays_reasoning_items`] on or off (Responses
    /// API): keep each reasoning item whole and send it back, to the
    /// endpoint and model that produced it, on later requests. Off by
    /// default, and not yet verified against a live endpoint.
    pub fn with_reasoning_item_replay(mut self, on: bool) -> Self {
        self.compat
            .get_or_insert_with(OpenAiCompat::default)
            .replays_reasoning_items = on;
        self
    }

    /// Turn [`OpenAiCompat::encrypted_reasoning`] on or off (OpenAI
    /// Responses / Azure OpenAI): keep a reasoning model's encrypted
    /// reasoning across tool calls. Off by default, and not yet verified
    /// against the live API.
    pub fn with_encrypted_reasoning(mut self, on: bool) -> Self {
        self.compat
            .get_or_insert_with(OpenAiCompat::default)
            .encrypted_reasoning = on;
        self
    }

    /// Re-resolve `cost` from `table` for this config's `(provider, id)`.
    ///
    /// When `table` lists the model its rates replace `cost`; when it does
    /// not, `cost` is left as it is. It **never clears a price**, so a
    /// partial table overrides exactly what it contains, as
    /// [`PriceTable::layered`] does. It needs no process-wide install: the
    /// table you pass is all it reads.
    ///
    /// Unlike the process-wide overrides this touches no global state, and
    /// it **applies to any config, gateways and custom endpoints included**
    /// (looked up under their own `provider`, e.g. `opencode-zen`): calling
    /// it is the caller saying "these are the prices I pay here". To repeat
    /// a constructor's own lookup against the process-wide table instead —
    /// which can clear a price, and never touches gateways — use
    /// [`reprice`](Self::reprice).
    ///
    /// ```
    /// # use yoagent::provider::{ModelConfig, PriceTable};
    /// # yoagent::provider::prices::global::clear_override(); // ignore a developer's YOAGENT_PRICES
    /// let mine = PriceTable::from_json_str(r#"{"schema": 1, "providers": {
    ///     "anthropic": {"claude-sonnet-5": {"input": 1.8, "output": 9.0}}}}"#)?;
    /// let config = ModelConfig::claude_sonnet_5().with_prices(&mine);
    /// assert_eq!(config.cost.unwrap().input_per_million, 1.8);
    /// # Ok::<(), yoagent::provider::PriceError>(())
    /// ```
    ///
    /// [`PriceTable::layered`]: super::PriceTable::layered
    pub fn with_prices(mut self, table: &super::PriceTable) -> Self {
        if let Some(cost) = table.cost(&self.provider, &self.id) {
            self.cost = Some(cost);
        }
        self
    }

    /// Take `context_window` and `max_tokens` from `table`'s entry for this
    /// config's `(provider, id)`, when that entry states the model's limits.
    ///
    /// [`with_prices`](Self::with_prices) copies an entry's rates and leaves
    /// the limits alone, and only the first-party constructors read a
    /// table's limits on their own. This applies the constructors' rule to
    /// any config, **gateways and custom endpoints included** (looked up
    /// under their own `provider`), from the table you pass alone: not the
    /// process-wide table, nor this crate's bundled limits. So a gateway's
    /// table can carry its models' limits and no caller sets them by hand.
    ///
    /// `context_window` becomes the entry's. `max_tokens` becomes half the
    /// model's most output, at most 64,000 (the constructors' rule), or the
    /// `max_tokens` the config has now when that is higher, cut to the
    /// model's most output if it exceeds it. So a figure you raised is kept
    /// as far as the model allows, and one you lowered is raised again:
    /// lower `max_tokens` after this call, not before. A model the table
    /// does not list, or lists without limits, leaves the config as it is.
    ///
    /// ```
    /// # use yoagent::provider::{ModelConfig, OpenAiCompat, PriceTable};
    /// let table = PriceTable::from_json_str(r#"{"schema": 1, "providers": {
    ///     "my-gateway": {"big-model": {"input": 1.0, "output": 4.0,
    ///         "context_window": 1000000, "max_output": 200000}}}}"#)?;
    /// let config = ModelConfig::openai_compat(
    ///     "https://gw.example/v1", "big-model", "my-gateway", OpenAiCompat::default())
    ///     .with_prices(&table)
    ///     .with_limits_from(&table);
    /// assert_eq!(config.context_window, 1_000_000);
    /// assert_eq!(config.max_tokens, 64_000);
    /// # Ok::<(), yoagent::provider::PriceError>(())
    /// ```
    pub fn with_limits_from(mut self, table: &super::PriceTable) -> Self {
        let limits = table
            .entry(&self.provider, &self.id)
            .and_then(|entry| entry.limits());
        if let Some(limits) = limits {
            (self.context_window, self.max_tokens) = config_limits(limits, self.max_tokens);
        }
        self
    }

    /// Create a config for any protocol without a dedicated preset
    /// (Bedrock, Vertex, Azure, or future protocols).
    ///
    /// Since `ModelConfig` is `#[non_exhaustive]`, this is the construction
    /// path when no `ModelConfig::*` preset fits. Defaults: 128K context,
    /// 16K max output, no compat flags — mutate fields to adjust.
    pub fn custom(
        api: ApiProtocol,
        provider: impl Into<String>,
        base_url: impl Into<String>,
        model_id: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            id: model_id.into(),
            name: name.into(),
            api,
            provider: provider.into(),
            base_url: base_url.into(),
            reasoning: false,
            context_window: 128_000,
            max_tokens: 16_000,
            cost: None,
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            compat: None,
            anthropic: None,
        }
    }

    /// Create a new Anthropic model config.
    ///
    /// For a `claude-…` id, the thinking mode, native structured outputs and
    /// the effort levels the model takes are inferred from it
    /// ([`AnthropicCompat::for_claude_id`]). Any other id (a model behind a
    /// Messages-protocol gateway, or a Claude id with a vendor prefix) gets
    /// no `AnthropicCompat`, so the provider's defaults apply: adaptive
    /// thinking, tool-forced structured outputs, and every effort level sent
    /// as asked — set the compat yourself for a model that lacks one. The
    /// context window and output limit are generic (200K / 16K) unless the
    /// bundled limits or a price table state the model's (see
    /// [`prices`](super::prices#limits));
    /// for a current model prefer its preset — [`claude_sonnet_5`](Self::claude_sonnet_5)
    /// and friends, or [`ModelConfig::preset`] by id — which sets those too.
    /// Pricing comes from the process-wide price table either way — none
    /// until the process installs one ([`prices`](crate::provider::prices)).
    pub fn anthropic(id: impl Into<String>, name: impl Into<String>) -> Self {
        let id = id.into();
        let compat = id
            .to_ascii_lowercase()
            .starts_with("claude-")
            .then(|| AnthropicCompat::for_claude_id(&id));
        let accepts_sampling_params = takes_sampling_params(&id);
        Self {
            id,
            name: name.into(),
            api: ApiProtocol::AnthropicMessages,
            provider: "anthropic".into(),
            base_url: "https://api.anthropic.com/v1".into(),
            reasoning: true,
            context_window: 200_000,
            max_tokens: 16_000,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: compat,
            compat: None,
        }
        .priced()
    }

    /// Claude Fable 5 — Anthropic's most capable model.
    /// 1M context; defaults to 64K of the model's 128K max output.
    pub fn claude_fable_5() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic: Some(AnthropicCompat::default().with_native_structured_output(true)),
            ..Self::anthropic("claude-fable-5", "Claude Fable 5")
        }
    }

    /// Claude Fable 5.1. 1M context; defaults to 64K of the model's 128K max
    /// output.
    ///
    /// **Not a drop-in for Fable 5 at the API level:**
    /// - Forced `tool_choice` (`any` / `tool`) is rejected with a 400. The
    ///   preset sets [`AnthropicCompat::native_structured_output`], so
    ///   [`Agent::prompt_structured`](crate::Agent::prompt_structured) uses
    ///   `output_config.format` and never forces a tool. So does a bare
    ///   `ModelConfig::anthropic("claude-fable-5-1", ..)`, which infers the
    ///   flag from the id; a config with an explicit `AnthropicCompat` that
    ///   leaves it off still forces one and gets the 400.
    /// - Thinking is always on (adaptive); `ThinkingLevel::Off` omits the
    ///   field rather than sending `disabled`, which this model rejects, and
    ///   the model still thinks at its default effort (`high`).
    /// - Thinking blocks are bound to the model that produced them, and editing
    ///   earlier turns invalidates them — switching a session to or from this
    ///   model with [`Agent::set_model`](crate::Agent::set_model) carries
    ///   blocks the other model cannot read.
    pub fn claude_fable_5_1() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic: Some(AnthropicCompat::default().with_native_structured_output(true)),
            ..Self::anthropic("claude-fable-5-1", "Claude Fable 5.1")
        }
    }

    /// Claude Fable 5.2. 1M context; defaults to 64K of the model's 128K max
    /// output.
    ///
    /// At the API level it behaves like Fable 5.1:
    /// - Thinking is always on (adaptive) and cannot be turned off;
    ///   `ThinkingLevel::Off` omits the field, and the model thinks at its
    ///   default effort. Budget-based thinking and `disabled` are a 400.
    /// - Forced `tool_choice` (`any` / `tool`) is a 400. The preset sets
    ///   [`AnthropicCompat::native_structured_output`], so
    ///   [`Agent::prompt_structured`](crate::Agent::prompt_structured) uses
    ///   `output_config.format` and never forces a tool.
    /// - `temperature`, `top_p` and `top_k` are to be omitted (a non-default
    ///   value is a 400);
    ///   [`accepts_sampling_params`](Self::accepts_sampling_params) is off,
    ///   so the agent loop sends none.
    ///
    /// On Bedrock (`ModelConfig::preset("bedrock", ..)`) the id is
    /// `anthropic.claude-fable-5-2`, which AWS serves only through its
    /// `global.` and `us.` inference profiles.
    pub fn claude_fable_5_2() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic: Some(AnthropicCompat::default().with_native_structured_output(true)),
            ..Self::anthropic("claude-fable-5-2", "Claude Fable 5.2")
        }
    }

    /// Claude Opus 5.5. 1M context; defaults to 64K of the model's 128K max
    /// output.
    ///
    /// **Not a drop-in for Opus 5 at the API level:**
    /// - Thinking is always on (adaptive) and cannot be disabled.
    ///   `ThinkingLevel::Off` omits the `thinking` field (the API rejects
    ///   `disabled` and budget-based thinking), so the model still thinks at
    ///   its default effort, `medium` — thinking tokens count against
    ///   `max_tokens` and bill as output. Other levels send `output_config.effort`
    ///   (`low` through `max` are all accepted).
    /// - Forced `tool_choice` (`any` / `tool`) is rejected with a 400. The
    ///   preset sets [`AnthropicCompat::native_structured_output`], so
    ///   [`Agent::prompt_structured`](crate::Agent::prompt_structured) uses
    ///   `output_config.format` and never forces a tool.
    /// - `temperature` (and `top_p` / `top_k`) other than the default is
    ///   rejected with a 400;
    ///   [`accepts_sampling_params`](Self::accepts_sampling_params) is off,
    ///   so the agent loop sends none.
    /// - Thinking blocks are bound to the model and the conversation prefix:
    ///   editing earlier turns invalidates them, and switching a session to
    ///   or from this model with [`Agent::set_model`](crate::Agent::set_model)
    ///   carries blocks the other model cannot read (Opus 5.5 reads Opus 5
    ///   and earlier Opus/Sonnet/Haiku thinking, but not Fable's).
    pub fn claude_opus_5_5() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic: Some(AnthropicCompat::default().with_native_structured_output(true)),
            ..Self::anthropic("claude-opus-5-5", "Claude Opus 5.5")
        }
    }

    /// Claude Opus 5. 1M context; defaults to 64K of the model's 128K max output.
    ///
    /// Opus 5 thinks whenever a request omits `thinking`, so `ThinkingLevel::Off`
    /// does not disable thinking here — the provider omits the field rather than
    /// sending `{"type": "disabled"}`, and those tokens still count against
    /// `max_tokens`. Any other level takes the adaptive path that
    /// `AnthropicCompat::default()` selects, which Opus 5 accepts unchanged.
    pub fn claude_opus_5() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic: Some(AnthropicCompat::default().with_native_structured_output(true)),
            ..Self::anthropic("claude-opus-5", "Claude Opus 5")
        }
    }

    /// Claude Opus 4.8. 1M context; defaults to 64K of the model's 128K max output.
    pub fn claude_opus_4_8() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic: Some(AnthropicCompat::default().with_native_structured_output(true)),
            ..Self::anthropic("claude-opus-4-8", "Claude Opus 4.8")
        }
    }

    /// Claude Sonnet 5. 1M context; defaults to 64K of the model's 128K max output.
    pub fn claude_sonnet_5() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic: Some(AnthropicCompat::default().with_native_structured_output(true)),
            ..Self::anthropic("claude-sonnet-5", "Claude Sonnet 5")
        }
    }

    /// Claude Sonnet 4.6 (a legacy model: Anthropic recommends Sonnet 5.5).
    /// 1M context; defaults to 64K of the model's 128K max output.
    ///
    /// Adaptive thinking ([`AnthropicCompat::default`]; Anthropic lists
    /// budget-based extended thinking as deprecated on it), default effort
    /// `high`. It uses the tokenizer of Sonnet 4.6 and earlier, not the newer
    /// one of Claude 4.7+.
    pub fn claude_sonnet_4_6() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            // Sonnet 4.6 takes `max` but not `xhigh` (it arrived with 4.7).
            anthropic: Some(
                AnthropicCompat::default()
                    .with_native_structured_output(true)
                    .with_xhigh_effort(false),
            ),
            ..Self::anthropic("claude-sonnet-4-6", "Claude Sonnet 4.6")
        }
    }

    /// Claude Haiku 4.5. 200K context; defaults to 32K of the model's 64K max output.
    ///
    /// Uses budget-based extended thinking ([`AnthropicCompat::legacy`]):
    /// Haiku 4.5 does not support adaptive thinking.
    pub fn claude_haiku_4_5() -> Self {
        Self {
            context_window: 200_000,
            max_tokens: 32_000,
            // Haiku 4.5 predates adaptive thinking: it accepts only
            // `{"type": "enabled", "budget_tokens": N}` and rejects
            // `{"type": "adaptive"}` with a 400.
            anthropic: Some(AnthropicCompat::legacy().with_native_structured_output(true)),
            ..Self::anthropic("claude-haiku-4-5", "Claude Haiku 4.5")
        }
    }

    /// Claude Sonnet 5.5. 1M context; defaults to 64K of the model's 128K max
    /// output.
    ///
    /// Adaptive thinking only: `budget_tokens` and `{"type": "disabled"}` are
    /// a 400, so `ThinkingLevel::Off` sends no thinking field and the model
    /// runs at its default effort (`high`). A non-default `temperature`,
    /// `top_p` or `top_k` is a 400 too, so
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off.
    pub fn claude_sonnet_5_5() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic: Some(AnthropicCompat::default().with_native_structured_output(true)),
            ..Self::anthropic("claude-sonnet-5-5", "Claude Sonnet 5.5")
        }
    }

    /// Claude Haiku 5.5. 1M context; defaults to 64K of the model's 128K max
    /// output.
    ///
    /// Adaptive thinking, unlike Haiku 4.5 (`budget_tokens` is a 400); its
    /// default effort is `medium`. `ThinkingLevel::Off` omits the thinking
    /// field, and Haiku 5.5 thinks at `medium` when it is absent (this crate
    /// never sends `{"type": "disabled"}`). A non-default `temperature`,
    /// `top_p` or `top_k` is a 400, so
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off.
    pub fn claude_haiku_5_5() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic: Some(AnthropicCompat::default().with_native_structured_output(true)),
            ..Self::anthropic("claude-haiku-5-5", "Claude Haiku 5.5")
        }
    }

    /// GPT-5.5. ~1M context; defaults to 64K of the model's 128K max output.
    /// Uses the Chat Completions API.
    ///
    /// Reasoning effort: `none`/`low`/`medium` (default)/`high`/`xhigh`, per
    /// the model page — so the ceiling is [`ReasoningEffortCeiling::XHigh`]
    /// (`ThinkingLevel::Max` sends `xhigh`). `ThinkingLevel::Off` omits the
    /// effort, which runs the model at its default (`medium`); this crate
    /// does not send `none`.
    pub fn gpt_5_5() -> Self {
        Self {
            reasoning: true,
            context_window: 1_000_000,
            max_tokens: 64_000,
            compat: Some(OpenAiCompat {
                max_reasoning_effort: ReasoningEffortCeiling::XHigh,
                ..OpenAiCompat::openai()
            }),
            ..Self::openai("gpt-5.5", "GPT-5.5")
        }
    }

    /// GPT-6 Astra (`gpt-6-astra`), OpenAI's most capable GPT-6 model.
    /// 1,050,000-token context; defaults to 64K of the model's 128K max output.
    ///
    /// **Uses the Responses API**
    /// ([`openai_responses`](Self::openai_responses)). OpenAI: "Chat
    /// Completions does not support function calling with GPT-6 Astra" — an
    /// agent with tools needs Responses.
    ///
    /// Reasoning effort: `low`/`medium`/`high`/`xhigh`/`max`, ceiling
    /// [`ReasoningEffortCeiling::Max`]. (Astra has no `none` rung: "Setting
    /// reasoning.effort … to none returns HTTP 400".) `ThinkingLevel::Off`
    /// omits the effort — which runs the model at its default, not without
    /// reasoning. `Minimal` is sent as `low` (GPT-6 has no `minimal`).
    ///
    /// **`temperature` is rejected** while reasoning effort is anything but
    /// `none` ("When reasoning effort is not `none`, remove `temperature`,
    /// `top_p`, and `top_logprobs`"), and Astra cannot run at `none`:
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off, so the agent loop
    /// sends no temperature.
    ///
    /// **Structured outputs are not enforced:** the Responses provider warns
    /// and ignores [`Agent::prompt_structured`](crate::Agent::prompt_structured)'s
    /// schema, so the reply is not constrained to it.
    pub fn gpt_6_astra() -> Self {
        Self::gpt_6("gpt-6-astra", "GPT-6 Astra")
    }

    /// GPT-6 Sol (`gpt-6-sol`), built for coding and agentic work.
    /// 1,050,000-token context; defaults to 64K of the model's 128K max output.
    ///
    /// **Uses the Responses API**
    /// ([`openai_responses`](Self::openai_responses)). On Chat Completions,
    /// OpenAI allows function calling "only with reasoning_effort set to
    /// none", which would forbid reasoning in any agent with tools.
    ///
    /// Reasoning effort: `none`/`low`/`medium` (default)/`high`/`xhigh`/`max`,
    /// ceiling [`ReasoningEffortCeiling::Max`]. `ThinkingLevel::Off` omits
    /// the effort, so the model runs at its default (`medium`); this crate
    /// does not send `none`.
    ///
    /// **`temperature` is rejected** unless the effort is `none`: "When
    /// reasoning effort is not `none`, remove `temperature`, `top_p`, and
    /// `top_logprobs`." This crate never sends `none`, so
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off and the agent loop
    /// sends no temperature.
    ///
    /// **Structured outputs are not enforced:** the Responses provider warns
    /// and ignores [`Agent::prompt_structured`](crate::Agent::prompt_structured)'s
    /// schema, so the reply is not constrained to it.
    pub fn gpt_6_sol() -> Self {
        Self::gpt_6("gpt-6-sol", "GPT-6 Sol")
    }

    /// GPT-6 Luna (`gpt-6-luna`), the efficient GPT-6 model for focused,
    /// high-volume tasks. 1,050,000-token context; defaults to 64K of the
    /// model's 128K max output.
    ///
    /// **Uses the Responses API**, for the same reason as
    /// [`gpt_6_sol`](Self::gpt_6_sol): Chat Completions allows function
    /// calling only at reasoning effort `none`.
    ///
    /// Reasoning effort: `none`/`low`/`medium` (default)/`high`/`xhigh`/`max`,
    /// ceiling [`ReasoningEffortCeiling::Max`]; `ThinkingLevel::Off` omits the
    /// effort (the model's default, `medium`). **`temperature` is rejected**
    /// unless the effort is `none`, which this crate never sends, so
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off.
    ///
    /// **Structured outputs are not enforced:** the Responses provider warns
    /// and ignores [`Agent::prompt_structured`](crate::Agent::prompt_structured)'s
    /// schema, so the reply is not constrained to it.
    pub fn gpt_6_luna() -> Self {
        Self::gpt_6("gpt-6-luna", "GPT-6 Luna")
    }

    /// GPT-6.1 Sol (`gpt-6.1-sol`), the successor to
    /// [`gpt_6_sol`](Self::gpt_6_sol) and Codex's default model.
    /// 1,050,000-token context (922,000 input); defaults to 64K of the
    /// model's 128K max output.
    ///
    /// **Uses the Responses API**: OpenAI supports tool calling for it only
    /// there.
    ///
    /// Reasoning effort: `low`/`medium` (default)/`high`/`xhigh`/`max`,
    /// ceiling [`ReasoningEffortCeiling::Max`]; `none` and `minimal` are not
    /// supported, so `Minimal` is sent as `low` and `ThinkingLevel::Off`
    /// omits the effort (the model's default). A `temperature` is rejected,
    /// so [`accepts_sampling_params`](Self::accepts_sampling_params) is off.
    ///
    /// **Structured outputs are not enforced:** the Responses provider warns
    /// and ignores [`Agent::prompt_structured`](crate::Agent::prompt_structured)'s
    /// schema.
    pub fn gpt_6_1_sol() -> Self {
        Self::gpt_6("gpt-6.1-sol", "GPT-6.1 Sol")
    }

    /// GPT-6.1 Terra (`gpt-6.1-terra`), the lower-cost sibling of
    /// [`gpt_6_1_sol`](Self::gpt_6_1_sol).
    /// 1,050,000-token context; defaults to 64K of the model's 128K max
    /// output.
    ///
    /// **Uses the Responses API**: OpenAI supports tool calling for it only
    /// there (the model is also served on Chat Completions and Batch).
    ///
    /// Reasoning effort: `none`/`low`/`medium` (default)/`high`/`xhigh`/`max`,
    /// ceiling [`ReasoningEffortCeiling::Max`]; unlike
    /// [`gpt_6_1_sol`](Self::gpt_6_1_sol) it accepts `none`, which this crate
    /// never sends — `ThinkingLevel::Off` omits the effort (the model's
    /// default). A `temperature` is rejected at that default, so
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off.
    ///
    /// **Structured outputs are not enforced:** the Responses provider warns
    /// and ignores [`Agent::prompt_structured`](crate::Agent::prompt_structured)'s
    /// schema.
    pub fn gpt_6_1_terra() -> Self {
        Self::gpt_6("gpt-6.1-terra", "GPT-6.1 Terra")
    }

    /// Shared shape of the GPT-6 presets. There is no bare `gpt-6` model id.
    ///
    /// `compat` carries only the effort capability here — the Responses
    /// provider reads nothing else from it. It starts from
    /// [`OpenAiCompat::openai`] so that switching `api` to Chat Completions
    /// yields correct flags rather than the bare defaults.
    fn gpt_6(id: &str, name: &str) -> Self {
        Self {
            reasoning: true,
            context_window: 1_050_000,
            max_tokens: 64_000,
            compat: Some(OpenAiCompat {
                max_reasoning_effort: ReasoningEffortCeiling::Max,
                ..OpenAiCompat::openai()
            }),
            ..Self::openai_responses(id, name)
        }
    }

    /// Gemini 4 Argon. 1,048,576-token context; defaults to the model's
    /// 65,536-token streaming output cap (a non-streaming request caps at
    /// 32,768; this crate streams).
    ///
    /// Thinking is always on: `thinkingLevel` `low`/`medium` (default)/`high`
    /// (`minimal` is an error, which this crate never sends to it);
    /// `ThinkingLevel::Off` sends no `thinkingConfig`, so the model runs at
    /// `medium`. Sampling parameters are ignored.
    ///
    /// **Deprecated by Google:** from 2026-12-15 requests to `gemini-4-argon`
    /// are routed to Gemini 4 Carbon. Prefer
    /// [`gemini_4_carbon`](Self::gemini_4_carbon).
    pub fn gemini_4_argon() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-4-argon", "Gemini 4 Argon")
        }
    }

    /// Gemini 4 Carbon (stable), the model Google routes Gemini 4 Argon to.
    /// 1,048,576-token context, shared by input, thinking and output;
    /// defaults to the model's 65,536-token streaming output cap (a
    /// non-streaming request caps at 32,768; this crate streams). Google's
    /// "long decode" (up to 1,048,576 output tokens over several requests
    /// joined by a continuation token) is not used.
    ///
    /// Thinking is always on: `thinkingLevel` `low`/`medium` (default)/`high`
    /// (`minimal` is an error, which this crate never sends to it);
    /// `ThinkingLevel::Off` sends no `thinkingConfig`, so the model runs at
    /// `medium`. Thinking tokens count against `max_tokens` and bill as
    /// output. Sampling parameters are ignored, so
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off.
    pub fn gemini_4_carbon() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-4-carbon", "Gemini 4 Carbon")
        }
    }

    /// Gemini 4 Neon (stable), which Google suggests over Carbon for faster
    /// responses. 1,048,576-token context, shared by input, thinking and
    /// output; 65,536 max output per request (long decode is not used).
    ///
    /// Thinking is always on: `thinkingLevel` `low`/`medium`/`high`
    /// (default)/`xhigh`; `minimal` is an error, which this crate never
    /// sends to it. `ThinkingLevel::Off` sends no `thinkingConfig`, so the
    /// model runs at `high`. `ThinkingLevel::XHigh` and `Max` send `XHIGH`.
    /// Sampling parameters are ignored (an out-of-range value is a 400), so
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off.
    pub fn gemini_4_neon() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-4-neon", "Gemini 4 Neon")
        }
    }

    /// Gemini 4 Hydrogen (stable), the lowest-priced Gemini 4 model.
    /// 1,048,576-token context, shared by input, thinking and output; 65,536
    /// max output per request (long decode is not used).
    ///
    /// Thinking is always on: `thinkingLevel` `low`/`medium`/`high`
    /// (default)/`xhigh`; `minimal` is an error, which this crate never
    /// sends to it. `ThinkingLevel::Off` sends no `thinkingConfig`, so the
    /// model runs at `high`. `ThinkingLevel::XHigh` and `Max` send `XHIGH`.
    /// Sampling parameters are ignored (an out-of-range value is a 400), so
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off.
    pub fn gemini_4_hydrogen() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-4-hydrogen", "Gemini 4 Hydrogen")
        }
    }

    /// Gemini 3.8 Flash. 1,048,576-token context, 65,536 max output.
    ///
    /// `thinkingLevel` `low`/`medium` (default)/`high`; `minimal` is an
    /// error, which this crate never sends to it.
    pub fn gemini_3_8_flash() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-3.8-flash", "Gemini 3.8 Flash")
        }
    }

    /// Gemini 3.6 Flash, Google's previous-generation Flash model (stable).
    /// 1,048,576-token context, 65,536 max output.
    ///
    /// `thinkingLevel` `minimal`/`low`/`medium` (default)/`high`;
    /// `ThinkingLevel::Off` sends no `thinkingConfig`, so the model runs at
    /// `medium` — use `ThinkingLevel::Minimal` for the least thinking.
    pub fn gemini_3_6_flash() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-3.6-flash", "Gemini 3.6 Flash")
        }
    }

    /// Gemini 3.5 Flash-Lite, Google's cost-efficient model for high-volume
    /// agentic tasks (stable). 1,048,576-token context, 65,536 max output.
    ///
    /// `thinkingLevel` `minimal` (default)/`low`/`medium`/`high`;
    /// `ThinkingLevel::Off` sends no `thinkingConfig`, so the model runs at
    /// `minimal`.
    pub fn gemini_3_5_flash_lite() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-3.5-flash-lite", "Gemini 3.5 Flash-Lite")
        }
    }

    /// Gemini 3.1 Flash-Lite (stable). 1,048,576-token context, 65,536 max
    /// output.
    ///
    /// `thinkingLevel` `minimal`/`low`/`medium`/`high`, as for every 3.x
    /// Flash-Lite: Google's thinking table lists neither this model nor its
    /// default level. `ThinkingLevel::Off` sends no `thinkingConfig`, so the
    /// model runs at that default.
    pub fn gemini_3_1_flash_lite() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-3.1-flash-lite", "Gemini 3.1 Flash-Lite")
        }
    }

    /// Gemini 3 Flash (preview, `gemini-3-flash-preview`), Google's legacy
    /// Flash model. 1,048,576-token context, 65,536 max output. A preview
    /// model: Google may change or retire it at short notice.
    ///
    /// `thinkingLevel` `minimal`/`low`/`medium`/`high` (default);
    /// `ThinkingLevel::Off` sends no `thinkingConfig`, so the model thinks at
    /// `high`.
    pub fn gemini_3_flash_preview() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-3-flash-preview", "Gemini 3 Flash Preview")
        }
    }

    /// Gemini 2.5 Flash-Lite. 1,048,576-token context, 65,536 max output.
    /// Google does not deprecate it ("remains available through the API until
    /// further notice", deprecations page, read 2026-11-09), but limits 2.5
    /// access to users who have used it before; new work should prefer
    /// [`gemini_3_5_flash_lite`](Self::gemini_3_5_flash_lite).
    ///
    /// A Gemini 2.x model: yoagent sends `thinkingBudget` (generateContent
    /// rejects `thinkingLevel` before Gemini 3), and thinking is off unless a
    /// [`ThinkingLevel`] other than `Off` asks for it.
    pub fn gemini_2_5_flash_lite() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-2.5-flash-lite", "Gemini 2.5 Flash-Lite")
        }
    }

    /// Gemini 3.1 Pro (preview, `gemini-3.1-pro-preview`). 1,048,576-token
    /// context, 65,536 max output. A preview model: Google may change or
    /// retire it at short notice.
    ///
    /// `thinkingLevel` `low`/`medium`/`high` (default); `minimal` is not
    /// supported (this crate sends `low` for `ThinkingLevel::Minimal`).
    /// `ThinkingLevel::Off` sends no `thinkingConfig`, so the model thinks at
    /// `high`.
    pub fn gemini_3_1_pro_preview() -> Self {
        Self {
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 65_536,
            ..Self::google("gemini-3.1-pro-preview", "Gemini 3.1 Pro Preview")
        }
    }

    /// Grok 4.7. 500,000-token context; xAI states no output limit beyond
    /// the context, so this defaults to 64K.
    ///
    /// Reasoning is always on: `reasoning_effort` `low`/`medium`/`high`
    /// (default)/`xhigh` ([`OpenAiCompat::xai`]'s ceiling); `ThinkingLevel::Off`
    /// omits it.
    pub fn grok_4_7() -> Self {
        Self {
            reasoning: true,
            context_window: 500_000,
            max_tokens: 64_000,
            ..Self::xai("grok-4.7", "Grok 4.7")
        }
    }

    /// Mistral Large 4 (public preview). 1M-token context per Mistral's model
    /// card; Mistral publishes no output limit, so this defaults to 32K.
    ///
    /// Reasoning (`reasoning_effort` `high` or `none`) is not sent by this
    /// preset: the model runs at its own default.
    pub fn mistral_large_4() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 32_768,
            ..Self::mistral("mistral-large-4", "Mistral Large 4")
        }
    }

    /// GLM-5.3. 1M-token context, 128K max output.
    ///
    /// Thinking is always on (`thinking.type` accepts only `enabled`); its
    /// `reasoning_effort` (`low`/`high`/`max`, default `max`) is not sent by
    /// this preset.
    pub fn glm_5_3() -> Self {
        Self {
            reasoning: true,
            context_window: 1_000_000,
            max_tokens: 128_000,
            ..Self::zai("glm-5.3", "GLM-5.3")
        }
    }

    /// GLM-5.3-Flash, the smaller GLM-5.3 model: [`glm_5_3`](Self::glm_5_3)'s
    /// shape.
    pub fn glm_5_3_flash() -> Self {
        Self {
            reasoning: true,
            context_window: 1_000_000,
            max_tokens: 128_000,
            ..Self::zai("glm-5.3-flash", "GLM-5.3-Flash")
        }
    }

    /// GLM-5.3-FlashX, the faster [`glm_5_3_flash`](Self::glm_5_3_flash)
    /// (~200 tokens/s per Z.ai): the same shape, thinking always on as for
    /// [`glm_5_3`](Self::glm_5_3).
    pub fn glm_5_3_flashx() -> Self {
        Self {
            reasoning: true,
            context_window: 1_000_000,
            max_tokens: 128_000,
            ..Self::zai("glm-5.3-flashx", "GLM-5.3-FlashX")
        }
    }

    /// Qwen3.8-Max on Alibaba Cloud Model Studio's international endpoint.
    /// 1,000,000-token context (991,808 input), 131,072 max output.
    ///
    /// The model thinks by default; this crate sends no thinking control for
    /// it, so `ThinkingLevel` has no effect here.
    pub fn qwen_3_8_max() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 131_072,
            ..Self::qwen("qwen3.8-max", "Qwen3.8-Max")
        }
    }

    /// Qwen3.8-Flash, the smaller Qwen3.8 model:
    /// [`qwen_3_8_max`](Self::qwen_3_8_max)'s shape.
    pub fn qwen_3_8_flash() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 131_072,
            ..Self::qwen("qwen3.8-flash", "Qwen3.8-Flash")
        }
    }

    /// Qwen3.8-Omni-Flash: [`qwen_3_8_flash`](Self::qwen_3_8_flash)'s shape
    /// (1M context, 131,072 max output) for an omni model — text, image,
    /// audio and video in, text out. This crate sends text and images only
    /// (an image costs 1 token per 32×32 px).
    ///
    /// The model thinks by default (`reasoning_effort` default `xhigh`);
    /// this crate sends no thinking control for it, so `ThinkingLevel` has
    /// no effect here. The model supports JSON mode but not JSON Schema, and
    /// [`Agent::prompt_structured`](crate::Agent::prompt_structured) sends a
    /// JSON Schema `response_format` on this provider — do not use it with
    /// this preset.
    ///
    /// **Endpoint unconfirmed:** Alibaba's examples use the workspace
    /// endpoint (`{WorkspaceId}.ap-southeast-1.maas.aliyuncs.com`), and
    /// nothing confirms the model is served on the `dashscope-intl` base URL
    /// this preset uses; change `base_url` if it is not.
    pub fn qwen_3_8_omni_flash() -> Self {
        Self {
            context_window: 1_000_000,
            max_tokens: 131_072,
            ..Self::qwen("qwen3.8-omni-flash", "Qwen3.8-Omni-Flash")
        }
    }

    /// Every named preset ([`claude_sonnet_5_5`](Self::claude_sonnet_5_5),
    /// [`gpt_6_sol`](Self::gpt_6_sol), [`grok_4_7`](Self::grok_4_7), …), each
    /// built as the iterator reaches it. The order is unspecified and changes
    /// as presets are added.
    ///
    /// For a host that takes a model as text: a preset sets the model's real
    /// context window, output limit and protocol, which a generic constructor
    /// cannot know — `ModelConfig::xai("grok-4.7", ..)` gets a 131K window
    /// and 4,096 output tokens where [`grok_4_7`](Self::grok_4_7) has 500K
    /// and 64K, and `ModelConfig::openai("gpt-6-sol", ..)` talks Chat
    /// Completions where [`gpt_6_sol`](Self::gpt_6_sol) uses the Responses
    /// API. Look one up with [`preset`](Self::preset); fall back to
    /// [`generic`](Self::generic) yourself, so you can tell the user its
    /// limits are guesses.
    ///
    /// Each config is priced as its constructor prices it (none until the
    /// process installs prices; see [`prices`](crate::provider::prices)).
    ///
    /// ```
    /// # use yoagent::provider::ModelConfig;
    /// assert!(ModelConfig::presets().any(|m| m.provider == "xai" && m.id == "grok-4.7"));
    /// ```
    pub fn presets() -> impl Iterator<Item = ModelConfig> {
        Self::PRESETS.iter().map(|(_, _, preset)| preset())
    }

    /// Every named preset: its provider and id as the constructor sets them,
    /// and the constructor. Keyed, so [`preset`](Self::preset) builds (and
    /// prices) only the match. A new preset belongs here too: the unit test
    /// `preset_table_keys_match_their_constructors` checks the keys, and
    /// `tests/preset_limits_test.rs` fails for a pinned preset left out.
    #[allow(clippy::type_complexity)]
    const PRESETS: &'static [(&'static str, &'static str, fn() -> Self)] = &[
        ("anthropic", "claude-fable-5", Self::claude_fable_5),
        ("anthropic", "claude-fable-5-1", Self::claude_fable_5_1),
        ("anthropic", "claude-fable-5-2", Self::claude_fable_5_2),
        ("anthropic", "claude-opus-5-5", Self::claude_opus_5_5),
        ("anthropic", "claude-opus-5", Self::claude_opus_5),
        ("anthropic", "claude-opus-4-8", Self::claude_opus_4_8),
        ("anthropic", "claude-sonnet-5", Self::claude_sonnet_5),
        ("anthropic", "claude-sonnet-4-6", Self::claude_sonnet_4_6),
        ("anthropic", "claude-haiku-4-5", Self::claude_haiku_4_5),
        ("anthropic", "claude-sonnet-5-5", Self::claude_sonnet_5_5),
        ("anthropic", "claude-haiku-5-5", Self::claude_haiku_5_5),
        ("openai", "gpt-5.5", Self::gpt_5_5),
        ("openai", "gpt-6-astra", Self::gpt_6_astra),
        ("openai", "gpt-6-sol", Self::gpt_6_sol),
        ("openai", "gpt-6-luna", Self::gpt_6_luna),
        ("openai", "gpt-6.1-sol", Self::gpt_6_1_sol),
        ("openai", "gpt-6.1-terra", Self::gpt_6_1_terra),
        ("google", "gemini-4-carbon", Self::gemini_4_carbon),
        ("google", "gemini-4-neon", Self::gemini_4_neon),
        ("google", "gemini-4-hydrogen", Self::gemini_4_hydrogen),
        ("google", "gemini-4-argon", Self::gemini_4_argon),
        ("google", "gemini-3.8-flash", Self::gemini_3_8_flash),
        ("google", "gemini-3.6-flash", Self::gemini_3_6_flash),
        (
            "google",
            "gemini-3.5-flash-lite",
            Self::gemini_3_5_flash_lite,
        ),
        (
            "google",
            "gemini-3.1-flash-lite",
            Self::gemini_3_1_flash_lite,
        ),
        (
            "google",
            "gemini-3-flash-preview",
            Self::gemini_3_flash_preview,
        ),
        (
            "google",
            "gemini-2.5-flash-lite",
            Self::gemini_2_5_flash_lite,
        ),
        (
            "google",
            "gemini-3.1-pro-preview",
            Self::gemini_3_1_pro_preview,
        ),
        ("xai", "grok-4.7", Self::grok_4_7),
        ("mistral", "mistral-large-4", Self::mistral_large_4),
        ("zai", "glm-5.3", Self::glm_5_3),
        ("zai", "glm-5.3-flash", Self::glm_5_3_flash),
        ("zai", "glm-5.3-flashx", Self::glm_5_3_flashx),
        ("qwen", "qwen3.8-max", Self::qwen_3_8_max),
        ("qwen", "qwen3.8-flash", Self::qwen_3_8_flash),
        ("qwen", "qwen3.8-omni-flash", Self::qwen_3_8_omni_flash),
    ];

    /// The named preset for exactly this `provider` and `id` (as
    /// [`provider`](Self::provider) and [`id`](Self::id) spell them), or
    /// `None` when there is none. Presets exist for `anthropic`, `openai`,
    /// `google`, `xai`, `mistral`, `zai` and `qwen`. Case-sensitive, with no
    /// aliases or prefixes: `("openai", "gpt-6-sol")` finds
    /// [`gpt_6_sol`](Self::gpt_6_sol); `("opencode-zen", "gpt-6-sol")`,
    /// `("openai_responses", "gpt-6-sol")` and `("openai", "GPT-6-Sol")` find
    /// nothing. Only the match is built.
    ///
    /// Two hosts of those models are resolved too, each to a config for that
    /// host carrying the vendor preset's context window, output limit and
    /// `reasoning` flag — and **no price** (`cost: None`; what they bill is
    /// not the vendor's list price):
    ///
    /// - `"bedrock"`: a Claude model on Amazon Bedrock by its Bedrock model id
    ///   (`anthropic.claude-sonnet-4-6`) or a cross-Region inference profile
    ///   id (`us.anthropic.claude-sonnet-4-6`, `global.…`; the geography
    ///   prefixes `us`, `us-gov`, `eu`, `apac`, `jp`, `au`, `ca`, `in`). The
    ///   id is kept as given; the config uses
    ///   [`ApiProtocol::BedrockConverseStream`] and the `us-east-1` endpoint,
    ///   so set [`base_url`](Self::base_url) to a Region the profile serves
    ///   (an `eu.` profile is called from an EU Region). Bedrock spells
    ///   Haiku 4.5 `anthropic.claude-haiku-4-5-20251001-v1:0`; the others are
    ///   the Anthropic id behind `anthropic.`. ARNs, other vendors' models
    ///   and unknown prefixes find nothing. Bedrock's ConverseStream sends
    ///   budget-based thinking for any `ThinkingLevel` but `Off` (see
    ///   [`BedrockProvider`](crate::provider::BedrockProvider)), which the
    ///   adaptive-only Claude models (Sonnet 5.5, Opus 5.5, Haiku 5.5,
    ///   Fable 5.1) reject.
    /// - `"openrouter"`: an OpenRouter model id, `<vendor>/<model>`, for the
    ///   vendors `anthropic`, `openai`, `google`, `x-ai` (xAI), `z-ai` (Z.ai),
    ///   `qwen` and `deepseek` — OpenRouter's Chat Completions endpoint
    ///   (`https://openrouter.ai/api/v1`, [`OpenAiCompat::openrouter`]). The
    ///   model is the vendor's id, except that OpenRouter writes a Claude
    ///   version with a dot (`anthropic/claude-sonnet-4.6` for
    ///   `claude-sonnet-4-6`); the dashed spelling, variants such as
    ///   `:batch`, and vendors without presets find nothing. Besides the
    ///   vendor's named presets, a vendor model whose limits yoagent knows
    ///   ([`ModelLimits::of`](super::ModelLimits::of)) is found too, with
    ///   those limits (`anthropic/claude-opus-4.6`, `deepseek/deepseek-v4-pro`;
    ///   `deepseek/deepseek-v4.1-flash` and `deepseek/deepseek-v4-flash` are
    ///   OpenRouter's names for DeepSeek's `deepseek-flash`).
    ///
    /// From `provider/id` text, split at the first `/` (Groq's and
    /// OpenRouter's ids contain one), and fall back to
    /// [`generic`](Self::generic):
    ///
    /// ```
    /// # use yoagent::provider::{ApiProtocol, ModelConfig};
    /// let sol = ModelConfig::preset("openai", "gpt-6-sol").unwrap();
    /// assert_eq!(sol.api, ApiProtocol::OpenAiResponses);
    /// assert!(ModelConfig::preset("openai", "gpt-4o").is_none());
    ///
    /// let (provider, id) = "groq/openai/gpt-oss-120b".split_once('/').unwrap();
    /// let config = ModelConfig::preset(provider, id).or_else(|| {
    ///     // No preset: unless `ModelLimits::of` knows the model's limits,
    ///     // those below are the provider's defaults, not this model's.
    ///     ModelConfig::generic(provider, id)
    /// });
    /// assert_eq!(config.unwrap().id, "openai/gpt-oss-120b");
    ///
    /// let bedrock = ModelConfig::preset("bedrock", "us.anthropic.claude-sonnet-4-6").unwrap();
    /// assert_eq!(bedrock.api, ApiProtocol::BedrockConverseStream);
    /// assert_eq!(bedrock.context_window, 1_000_000);
    /// assert!(bedrock.cost.is_none());
    ///
    /// let routed = ModelConfig::preset("openrouter", "anthropic/claude-sonnet-4.6").unwrap();
    /// assert_eq!(routed.id, "anthropic/claude-sonnet-4.6");
    /// assert!(ModelConfig::preset("openrouter", "anthropic/claude-sonnet-4-6").is_none());
    ///
    /// // No named preset, but the bundled limits state its limits.
    /// assert!(ModelConfig::preset("anthropic", "claude-opus-4-6").is_none());
    /// assert_eq!(ModelConfig::anthropic("claude-opus-4-6", "x").context_window, 1_000_000);
    /// let legacy = ModelConfig::preset("openrouter", "anthropic/claude-opus-4.6").unwrap();
    /// assert_eq!((legacy.context_window, legacy.max_tokens), (1_000_000, 64_000));
    /// ```
    pub fn preset(provider: &str, id: &str) -> Option<ModelConfig> {
        match provider {
            "bedrock" => Self::bedrock_preset(id),
            "openrouter" => Self::openrouter_preset(id),
            _ => Self::named_preset(provider, id),
        }
    }

    /// Whether [`PRESETS`](Self::PRESETS) has a row for exactly `provider`
    /// and `id` (nothing is built).
    pub(crate) fn has_named_preset(provider: &str, id: &str) -> bool {
        Self::PRESETS
            .iter()
            .any(|(p, i, _)| *p == provider && *i == id)
    }

    /// The row of [`PRESETS`](Self::PRESETS) for exactly `provider` and `id`,
    /// built.
    fn named_preset(provider: &str, id: &str) -> Option<ModelConfig> {
        Self::PRESETS
            .iter()
            .find(|(p, i, _)| *p == provider && *i == id)
            .map(|(_, _, preset)| preset())
    }

    /// The Anthropic model id behind a Bedrock model id or cross-Region
    /// inference profile id — the id [`preset("bedrock", ..)`](Self::preset)
    /// resolves, by the same rules (prefixes `global`, `us`, `us-gov`, `eu`,
    /// `apac`, `jp`, `au`, `ca`, `in`; Bedrock's spelling of Haiku 4.5), or
    /// `None` where that finds nothing. Only Claude models with a yoagent
    /// preset, or with bundled limits (Opus 4.7, 4.6 and
    /// 4.5), are mapped (Bedrock ids are listed as AWS's model cards spell
    /// them — `anthropic.claude-opus-4-6-v1`,
    /// `anthropic.claude-opus-4-5-20251101-v1:0`; others are added when
    /// verified).
    ///
    /// For pricing Bedrock yourself: the Bedrock preset is unpriced, because
    /// Bedrock bills its own rates — regional and geographic profiles and
    /// in-Region calls bill 10% more than `global` ones — so look the
    /// Anthropic rates up by this id and apply your own Bedrock rule.
    ///
    /// ```
    /// # use yoagent::provider::ModelConfig;
    /// assert_eq!(
    ///     ModelConfig::bedrock_anthropic_id("us.anthropic.claude-sonnet-4-6").as_deref(),
    ///     Some("claude-sonnet-4-6")
    /// );
    /// assert_eq!(
    ///     ModelConfig::bedrock_anthropic_id("anthropic.claude-haiku-4-5-20251001-v1:0").as_deref(),
    ///     Some("claude-haiku-4-5")
    /// );
    /// assert_eq!(ModelConfig::bedrock_anthropic_id("xx.anthropic.claude-sonnet-4-6"), None);
    ///
    /// // The vendor's rates, once a price table is installed (`None` before).
    /// let id = ModelConfig::bedrock_anthropic_id("eu.anthropic.claude-sonnet-4-6").unwrap();
    /// let _rates = ModelConfig::preset("anthropic", &id).and_then(|c| c.cost);
    /// ```
    pub fn bedrock_anthropic_id(id: &str) -> Option<String> {
        let model = match id.split_once('.') {
            Some((prefix, rest)) if BEDROCK_PROFILE_PREFIXES.contains(&prefix) => rest,
            _ => id,
        };
        let model = model.strip_prefix("anthropic.")?;
        BEDROCK_CLAUDE_IDS
            .iter()
            .find(|(b, _)| *b == model)
            .map(|(_, anthropic_id)| (*anthropic_id).to_owned())
    }

    /// A Claude preset on Amazon Bedrock (see [`preset`](Self::preset)): the
    /// named preset, else a model whose limits `resolved_limits` finds (built
    /// by the generic constructor, which reads them), as for OpenRouter.
    fn bedrock_preset(id: &str) -> Option<ModelConfig> {
        let anthropic_id = Self::bedrock_anthropic_id(id)?;
        let vendor = Self::named_preset("anthropic", &anthropic_id).or_else(|| {
            super::prices::global::resolved_limits("anthropic", &anthropic_id)
                .and_then(|_| Self::generic("anthropic", &anthropic_id))
        })?;
        Some(Self {
            id: id.to_owned(),
            api: ApiProtocol::BedrockConverseStream,
            provider: "bedrock".into(),
            base_url: BEDROCK_PRESET_BASE_URL.into(),
            cost: None,
            list_priced: false,
            image_input: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: None,
            ..vendor
        })
    }

    /// A vendor preset behind OpenRouter (see [`preset`](Self::preset)).
    fn openrouter_preset(id: &str) -> Option<ModelConfig> {
        if OPENROUTER_UNLISTED.contains(&id) {
            return None;
        }
        let (vendor, model) = id.split_once('/')?;
        let (_, provider) = OPENROUTER_VENDORS.iter().find(|(v, _)| *v == vendor)?;
        let model = OPENROUTER_SPELLINGS
            .iter()
            .find(|(routed, _)| *routed == id)
            .map_or(model, |(_, vendor_id)| vendor_id);
        // A named preset, else a vendor model whose limits `resolved_limits`
        // finds (built by the vendor's generic constructor, which reads them).
        let preset = if *provider == "anthropic" {
            Self::PRESETS
                .iter()
                .find(|(p, i, _)| *p == "anthropic" && openrouter_claude_id(i) == model)
                .map(|(_, _, preset)| preset())
                .or_else(|| {
                    super::prices::global::ids_with_limits("anthropic")
                        .into_iter()
                        .find(|i| openrouter_claude_id(i) == model)
                        .and_then(|i| Self::generic("anthropic", &i))
                })
        } else {
            Self::named_preset(provider, model).or_else(|| {
                // Not a preset: at most the presets' rule's 64K. A vendor's
                // own default can be far higher (DeepSeek's constructor asks
                // for 384,000), more than some of the hosts OpenRouter
                // routes a model to will write.
                super::prices::global::resolved_limits(provider, model)
                    .and_then(|_| Self::generic(provider, model))
                    .map(|config| Self {
                        max_tokens: config.max_tokens.min(OPENROUTER_MAX_TOKENS),
                        ..config
                    })
            })
        }?;
        Some(Self {
            id: id.to_owned(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "openrouter".into(),
            base_url: OPENROUTER_BASE_URL.into(),
            cost: None,
            list_priced: false,
            image_input: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::openrouter()),
            ..preset
        })
    }

    /// A config for `id` at a first-party `provider` from that provider's
    /// generic constructor, with `id` as the name — **never a preset**, so
    /// its context window and output limit are the provider's defaults, not
    /// the model's, unless the price table states the model's limits (see
    /// [`prices`](super::prices#limits); check [`preset`](Self::preset)
    /// first). The providers are
    /// those in [`PRICED_PROVIDERS`](super::PRICED_PROVIDERS):
    /// [`anthropic`](Self::anthropic), `openai` (see below),
    /// [`google`](Self::google), [`xai`](Self::xai), [`groq`](Self::groq),
    /// [`deepseek`](Self::deepseek), [`mistral`](Self::mistral),
    /// [`zai`](Self::zai), [`minimax`](Self::minimax), [`qwen`](Self::qwen),
    /// [`meta`](Self::meta). `None` for any other provider (gateways, local
    /// servers and custom endpoints need a base URL; build those with their
    /// own constructors). Case-sensitive.
    ///
    /// For `openai`, a reasoning model's id (anything but the `gpt-3*`,
    /// `gpt-4*`, `chatgpt-*` and `*-chat*` families) gets
    /// [`openai_responses`](Self::openai_responses): OpenAI restricts
    /// function calling for its reasoning models on Chat Completions. The
    /// others get [`openai`](Self::openai) (Chat Completions).
    ///
    /// ```
    /// # use yoagent::provider::{ApiProtocol, ModelConfig};
    /// assert_eq!(ModelConfig::generic("xai", "grok-4.6").unwrap().context_window, 131_072);
    /// // A preset id still gets the generic defaults here.
    /// assert_eq!(ModelConfig::generic("xai", "grok-4.7").unwrap().context_window, 131_072);
    /// assert_eq!(ModelConfig::generic("openai", "gpt-6.2-sol").unwrap().api, ApiProtocol::OpenAiResponses);
    /// assert_eq!(ModelConfig::generic("openai", "gpt-4o").unwrap().api, ApiProtocol::OpenAiCompletions);
    /// assert!(ModelConfig::generic("ollama", "llama3").is_none());
    /// ```
    pub fn generic(provider: &str, id: &str) -> Option<ModelConfig> {
        let generic: fn(String, String) -> Self = match provider {
            "anthropic" => Self::anthropic,
            "openai" if openai_id_is_reasoning(id) => Self::openai_responses,
            "openai" => Self::openai,
            "google" => Self::google,
            "xai" => Self::xai,
            "groq" => Self::groq,
            "deepseek" => Self::deepseek,
            "mistral" => Self::mistral,
            "zai" => Self::zai,
            "minimax" => Self::minimax,
            "qwen" => Self::qwen,
            "meta" => Self::meta,
            _ => return None,
        };
        Some(generic(id.to_owned(), id.to_owned()))
    }

    /// Whether this config's context window and output limit are exactly a
    /// first-party provider's own defaults (its generic constructor's, or
    /// for `openai` either of its two constructors', before any table
    /// lookup), and neither a [`preset`](Self::preset) for this provider and
    /// id nor the price table's limits for it are those limits: nobody
    /// looked the model's real limits up. A config built before the table
    /// listed the model is still judged a guess.
    ///
    /// Only a config a first-party generic constructor built (the private
    /// `list_priced` marker), still at that constructor's `base_url`, is
    /// judged: gateways, local servers and custom endpoints
    /// ([`openai_compat`](Self::openai_compat), [`custom`](Self::custom), a
    /// changed base URL) never are, whatever their `provider` string. Nor is
    /// [`anthropic`](Self::anthropic) with an id not starting `claude-`,
    /// which is that constructor's mark of a gateway model.
    pub(crate) fn has_default_limits(&self) -> bool {
        if !self.list_priced
            || (self.provider == "anthropic"
                && !self.id.to_ascii_lowercase().starts_with("claude-"))
        {
            return false;
        }
        let limits = (self.context_window, self.max_tokens);
        let of = |c: &Self| (c.context_window, c.max_tokens);
        // The provider's own defaults: built for an id no table lists, so a
        // listed model's looked-up limits are not mistaken for them.
        let defaults: Vec<Self> = match self.provider.as_str() {
            "openai" => vec![
                Self::openai(String::new(), String::new()),
                Self::openai_responses(String::new(), String::new()),
            ],
            provider => Self::generic(provider, "").into_iter().collect(),
        };
        let listed = super::prices::global::resolved_limits(&self.provider, &self.id);
        defaults.iter().any(|d| {
            of(d) == limits
                && d.base_url == self.base_url
                // Built from the table's limits (which may equal the
                // defaults), not left on the guess. A config built before
                // the table listed the model is still a guess.
                && listed.map(|l| config_limits(l, d.max_tokens)) != Some(limits)
        }) && Self::preset(&self.provider, &self.id).is_none_or(|p| of(&p) != limits)
    }

    /// Warn, once per provider and id in this process, when
    /// [`has_default_limits`](Self::has_default_limits): the context window
    /// drives compaction and the output limit caps every answer, so a guess
    /// should be visible. Called where a config becomes an agent's
    /// ([`Agent::from_config`](crate::Agent::from_config) and the other
    /// constructors, [`Agent::set_model`](crate::Agent::set_model),
    /// [`SubAgentTool`](crate::SubAgentTool)'s constructors), not by the
    /// constructors themselves: presets are built from them, and a caller
    /// may set the limits after building.
    pub(crate) fn warn_if_default_limits(&self) {
        if !self.has_default_limits() || !first_default_limits(&self.provider, &self.id) {
            return;
        }
        let (provider, model) = (self.provider.as_str(), self.id.as_str());
        let hint = if Self::preset(provider, model).is_some() {
            format!("ModelConfig::preset(\"{provider}\", \"{model}\") has the model's limits")
        } else if super::prices::global::resolved_limits(provider, model).is_some() {
            "yoagent knows this model's limits now (ModelLimits::of); build the config again \
             to use them, or ignore this if you set these limits on purpose"
                .into()
        } else {
            "set `context_window` and `max_tokens` on the ModelConfig to the model's own".into()
        };
        tracing::warn!(
            provider,
            model,
            context_window = self.context_window,
            max_tokens = self.max_tokens,
            "model {provider}/{model}: the context window ({}) and output limit ({}) are \
             {provider}'s generic defaults, not this model's; {hint}. Logged once per model.",
            self.context_window,
            self.max_tokens,
        );
    }

    /// Create a new OpenAI model config (Chat Completions).
    ///
    /// Generic limits: 128K context, 4,096 output tokens. OpenAI's current
    /// models have presets with their real limits and protocol —
    /// [`gpt_5_5`](Self::gpt_5_5), and on the Responses API
    /// [`gpt_6_astra`](Self::gpt_6_astra), [`gpt_6_sol`](Self::gpt_6_sol),
    /// [`gpt_6_luna`](Self::gpt_6_luna), [`gpt_6_1_sol`](Self::gpt_6_1_sol),
    /// [`gpt_6_1_terra`](Self::gpt_6_1_terra);
    /// prefer them (or [`ModelConfig::preset`]). Given a GPT-6 id, this
    /// constructor still talks Chat Completions, where OpenAI restricts
    /// function calling for those models.
    pub fn openai(id: impl Into<String>, name: impl Into<String>) -> Self {
        let id = id.into();
        let accepts_sampling_params = takes_sampling_params(&id);
        Self {
            id,
            name: name.into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            reasoning: false,
            context_window: 128_000,
            max_tokens: 4096,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::openai()),
        }
        .priced()
    }

    /// Create a config for OpenAI's **Responses API** (`POST /v1/responses`).
    ///
    /// [`openai`](Self::openai) targets Chat Completions; this targets the
    /// Responses API, OpenAI's native interface for reasoning models (it
    /// streams reasoning summaries and reports cache writes). With
    /// [`Agent::from_config`](crate::Agent::from_config) it resolves to
    /// [`OpenAiResponsesProvider`](crate::provider::OpenAiResponsesProvider)
    /// and reads the key from `OPENAI_API_KEY`.
    ///
    /// Priced when the process-wide price table lists the id (as for
    /// [`openai`](Self::openai); nothing is listed until the process installs
    /// prices), else `cost: None`; set `cost` for a model it does not list.
    ///
    /// Generic limits: 128K context, 16K output tokens. The GPT-6 models have
    /// presets with their real limits (1,050,000 / 64K) and effort ceiling —
    /// [`gpt_6_astra`](Self::gpt_6_astra), [`gpt_6_sol`](Self::gpt_6_sol),
    /// [`gpt_6_luna`](Self::gpt_6_luna), [`gpt_6_1_sol`](Self::gpt_6_1_sol),
    /// [`gpt_6_1_terra`](Self::gpt_6_1_terra);
    /// prefer them (or [`ModelConfig::preset`]).
    ///
    /// `compat` is `None`, so reasoning effort tops out at `high`
    /// (`ThinkingLevel::Off` always omits it). For a model with a higher
    /// ceiling, set `compat` to an [`OpenAiCompat`] carrying
    /// [`max_reasoning_effort`](OpenAiCompat::max_reasoning_effort) — the
    /// Responses provider reads that field, `encrypted_reasoning` and
    /// `replays_reasoning_items`, and
    /// ignores the rest.
    ///
    /// **`reasoning` is inferred from the id.** It is `false` for OpenAI's
    /// non-reasoning families — ids starting with `gpt-3`, `gpt-4` (so
    /// `gpt-4o`, `gpt-4.1`, …) or `chatgpt-`, and any id containing `-chat`
    /// (`gpt-5-chat-latest`) — and `true` for everything else (the o-series,
    /// `gpt-5*`, the GPT-6 models, and ids it does not know). It matters
    /// once encrypted reasoning is on ([`with_encrypted_reasoning`](Self::with_encrypted_reasoning)):
    /// a reasoning model's request then asks for
    /// `include: ["reasoning.encrypted_content"]`, which a non-reasoning
    /// model rejects with a 400 ("Encrypted content is not supported with
    /// this model"). It also drives the warning for a `ThinkingLevel` set on
    /// a model not marked as reasoning. Set `config.reasoning` afterwards to override the
    /// inference either way.
    pub fn openai_responses(id: impl Into<String>, name: impl Into<String>) -> Self {
        let id = id.into();
        let reasoning = openai_id_is_reasoning(&id);
        let accepts_sampling_params = takes_sampling_params(&id);
        Self {
            id,
            name: name.into(),
            api: ApiProtocol::OpenAiResponses,
            provider: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            reasoning,
            context_window: 128_000,
            max_tokens: 16_000,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: None,
        }
        .priced()
    }

    /// Create a config for a local OpenAI-compatible server (LM Studio, Ollama, etc.).
    /// No API key required — sends an empty Bearer token.
    pub fn local(base_url: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            id: model_id.into(),
            name: "Local Model".into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "local".into(),
            base_url: base_url.into(),
            reasoning: false,
            context_window: 128_000,
            max_tokens: 4096,
            cost: None,
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::default()),
        }
    }

    /// Create a config for a model served by OpenCode Zen
    /// (<https://opencode.ai/docs/zen>), OpenCode's pay-per-use gateway.
    ///
    /// Zen serves each model family over a different protocol; the protocol is
    /// selected from the model id:
    /// - `gpt-*`, `grok-*`, `muse-spark-*` → OpenAI Responses API
    ///   (pair with `OpenAiResponsesProvider`)
    /// - `claude-*`, `qwen*` → Anthropic Messages API (pair with `AnthropicProvider`)
    /// - everything else (DeepSeek, MiniMax, GLM, Kimi, ...) → Chat Completions
    ///   (pair with `OpenAiCompatProvider`)
    ///
    /// Gemini models are not supported — Zen serves them over a Google-native
    /// endpoint shape yoagent does not target. A `gemini-*` id falls through to
    /// Chat Completions (with a warning) and will likely fail at request time.
    /// Jev models (`jev-*`) are not supported either: Zen serves them on its
    /// `/systemone` evaluation endpoint. They fall through the same way, with
    /// a warning.
    ///
    /// `claude-*` ids get [`AnthropicCompat::for_claude_id`]: budget thinking
    /// before Claude 4.6, adaptive from 4.6 (with the effort levels the
    /// model takes), and native structured outputs
    /// from 4.5 (so `prompt_structured` works on Fable 5.1 and Opus 5.5).
    ///
    /// The routing mirrors the Zen endpoint table as of September 2026; if a model
    /// errors, verify its protocol against `https://opencode.ai/zen/v1/models`.
    ///
    /// Context window and max output default conservatively (128K / 16K);
    /// override the fields for models with larger limits.
    pub fn opencode_zen(model_id: impl Into<String>) -> Self {
        Self::opencode(model_id.into(), OpenCodeGateway::Zen)
    }

    /// Create a config for a model served by OpenCode Go
    /// (<https://opencode.ai/docs/go>), OpenCode's subscription gateway for
    /// open models.
    ///
    /// Protocol is selected from the model id:
    /// - `gpt-*`, `grok-*`, `muse-spark-*` → OpenAI Responses API
    ///   (pair with `OpenAiResponsesProvider`)
    /// - `qwen*`, `minimax-*` → Anthropic Messages API (pair with `AnthropicProvider`)
    /// - everything else (GLM, Kimi, DeepSeek, MiMo, ...) → Chat Completions
    ///   (pair with `OpenAiCompatProvider`)
    ///
    /// The routing mirrors the Go endpoint table as of September 2026.
    pub fn opencode_go(model_id: impl Into<String>) -> Self {
        Self::opencode(model_id.into(), OpenCodeGateway::Go)
    }

    fn opencode(id: String, gateway: OpenCodeGateway) -> Self {
        let lower = id.to_ascii_lowercase();
        if lower.starts_with("gemini-") {
            tracing::warn!(
                "OpenCode serves Gemini models over a Google-native endpoint yoagent \
                 does not target; '{}' is routed to /chat/completions and will likely \
                 fail at request time",
                id
            );
        } else if lower.starts_with("jev-") {
            tracing::warn!(
                "OpenCode serves Jev models on its /systemone evaluation endpoint, \
                 which yoagent does not target; '{}' is routed to /chat/completions \
                 and will likely fail at request time",
                id
            );
        }
        let anthropic_protocol = match gateway {
            OpenCodeGateway::Zen => lower.starts_with("claude-") || lower.starts_with("qwen"),
            OpenCodeGateway::Go => lower.starts_with("qwen") || lower.starts_with("minimax-"),
        };
        let (api, reasoning, compat, anthropic) = if anthropic_protocol {
            (
                ApiProtocol::AnthropicMessages,
                true,
                None,
                // Gateways use OpenAI-style Bearer auth, not x-api-key.
                // Claude ids carry their generation's thinking mode and
                // structured-output support; other families (Qwen, MiniMax)
                // keep the defaults.
                Some(
                    if lower.starts_with("claude-") {
                        AnthropicCompat::for_claude_id(&lower)
                    } else {
                        AnthropicCompat::default()
                    }
                    .with_bearer_auth(true),
                ),
            )
        } else if lower.starts_with("gpt-")
            || lower.starts_with("grok-")
            || lower.starts_with("muse-spark-")
        {
            // Both gateways serve these families on `/responses` only.
            (ApiProtocol::OpenAiResponses, true, None, None)
        } else {
            (
                ApiProtocol::OpenAiCompletions,
                false,
                Some(OpenAiCompat::default()),
                None,
            )
        };
        let accepts_sampling_params = takes_sampling_params(&id);
        Self {
            id: id.clone(),
            name: id,
            api,
            provider: gateway.provider_name().into(),
            base_url: gateway.base_url().into(),
            reasoning,
            context_window: 128_000,
            max_tokens: 16_000,
            cost: None,
            list_priced: false,
            image_input: true,
            accepts_sampling_params,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            compat,
            anthropic,
        }
    }

    /// Create a config for a custom OpenAI-compatible endpoint with explicit compat flags.
    pub fn openai_compat(
        base_url: impl Into<String>,
        model_id: impl Into<String>,
        provider: impl Into<String>,
        compat: OpenAiCompat,
    ) -> Self {
        let id = model_id.into();
        Self {
            id: id.clone(),
            name: id,
            api: ApiProtocol::OpenAiCompletions,
            provider: provider.into(),
            base_url: base_url.into(),
            reasoning: false,
            context_window: 128_000,
            max_tokens: 4096,
            cost: None,
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(compat),
        }
    }

    /// Create a config for Ollama's OpenAI-compatible API.
    ///
    /// Default local base URL: `http://localhost:11434/v1`.
    pub fn ollama(base_url: impl Into<String>, model_id: impl Into<String>) -> Self {
        let id = model_id.into();
        Self {
            id: id.clone(),
            name: id,
            api: ApiProtocol::OpenAiCompletions,
            provider: "ollama".into(),
            base_url: base_url.into(),
            reasoning: false,
            context_window: 128_000,
            max_tokens: 4096,
            cost: None,
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::ollama()),
        }
    }

    /// Create a new Z.ai (Zhipu AI) model config.
    ///
    /// Models: `glm-4.7`, `glm-4.5-air`, `glm-5`, etc. Generic limits: 128K
    /// context, 4,096 output tokens. GLM-5.3 has presets with its real
    /// limits (1M / 128K) — [`glm_5_3`](Self::glm_5_3),
    /// [`glm_5_3_flash`](Self::glm_5_3_flash),
    /// [`glm_5_3_flashx`](Self::glm_5_3_flashx); prefer them (or [`ModelConfig::preset`]), which set those too.
    pub fn zai(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "zai".into(),
            base_url: "https://api.z.ai/api/paas/v4".into(),
            reasoning: false,
            context_window: 128_000,
            max_tokens: 4096,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::zai()),
        }
        .priced()
    }

    /// Create a new Meta Model API config (Muse Spark, Muse Wonder).
    ///
    /// Models: `muse-spark-1.1`/`1.2`/`1.3`, `muse-wonder-1.0`. Meta documents
    /// a 1,048,576-token context for all of them and a 128K max output for
    /// Muse Spark (in its integration examples); this constructor uses those
    /// limits for every id, Muse Wonder's output included (unpublished).
    /// Meta has no named preset.
    /// US-only public preview as of July 2026. OpenAI-compatible endpoint at
    /// `https://api.meta.ai/v1`. Key resolves from `META_API_KEY`, then
    /// Meta's documented `MODEL_API_KEY`.
    ///
    /// Reasoning: Meta's endpoint defaults to `reasoning_effort: medium`
    /// server-side. Set a [`ThinkingLevel`] to
    /// tune it; `Off` omits the field, which means Meta's default (medium)
    /// applies — not "no reasoning". The effort ceiling is `High`, so
    /// `XHigh` and `Max` are sent as `high`, although Meta documents `xhigh`
    /// for every Muse model and `max` for `muse-wonder-1.0` and
    /// `muse-spark-1.3`.
    ///
    /// Priced per model id when the process-wide price table lists it (see
    /// [`prices`](crate::provider::prices)). The `-contributor` ids of
    /// `muse-spark-1.2` and `muse-spark-1.3` bill far below the standard
    /// ids, so price each id by its own entry. See [`CostConfig`].
    pub fn meta(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "meta".into(),
            base_url: "https://api.meta.ai/v1".into(),
            reasoning: true,
            context_window: 1_048_576,
            max_tokens: 131_072,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::meta()),
        }
        .priced()
    }

    /// Create a new MiniMax model config.
    ///
    /// Models: `MiniMax-M3`, `MiniMax-M2.7`, etc. Served from
    /// `https://api.minimax.io/v1`. Limits: 1M context, 4,096 output tokens
    /// (no named preset; raise `max_tokens` for longer replies).
    pub fn minimax(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "minimax".into(),
            base_url: "https://api.minimax.io/v1".into(),
            reasoning: false,
            context_window: 1_000_000,
            max_tokens: 4096,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::minimax()),
        }
        .priced()
    }

    /// Create a new Qwen / DashScope model config.
    ///
    /// Models: `qwen3.6-plus`, `qwen3.5-plus`, `qwen-plus`, `qwen-flash`, etc.
    /// Generic limits: 128K context, 4,096 output tokens. Qwen3.8 has presets
    /// with its real limits (1M / 131,072) —
    /// [`qwen_3_8_max`](Self::qwen_3_8_max),
    /// [`qwen_3_8_flash`](Self::qwen_3_8_flash),
    /// [`qwen_3_8_omni_flash`](Self::qwen_3_8_omni_flash); prefer them (or [`ModelConfig::preset`]), which set those too.
    pub fn qwen(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "qwen".into(),
            base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1".into(),
            reasoning: true,
            context_window: 128_000,
            max_tokens: 4096,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::qwen()),
        }
        .priced()
    }

    /// Create a new xAI (Grok) model config.
    ///
    /// For any Grok model id. Generic limits: 131,072-token context, 4,096
    /// output tokens, reasoning not marked. Grok 4.7 has a preset with its
    /// real limits (500K / 64K, always reasoning) —
    /// [`grok_4_7`](Self::grok_4_7); use it (or [`ModelConfig::preset`])
    /// rather than `xai("grok-4.7", ..)`, which would stop replies at 4K.
    pub fn xai(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "xai".into(),
            base_url: "https://api.x.ai/v1".into(),
            reasoning: false,
            context_window: 131_072,
            max_tokens: 4096,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::xai()),
        }
        .priced()
    }

    /// Create a new Groq model config.
    ///
    /// Models: `openai/gpt-oss-120b`, `openai/gpt-oss-20b`, etc. Limits: 128K
    /// context, 4,096 output tokens (no named preset; raise `max_tokens` for
    /// longer replies).
    pub fn groq(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            reasoning: false,
            context_window: 128_000,
            max_tokens: 4096,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::groq()),
        }
        .priced()
    }

    /// Create a new DeepSeek model config.
    ///
    /// Models: `deepseek-flash` (V4.1 Flash, snapshot `DeepSeek-V4.1-Flash-1017`,
    /// which takes images), `deepseek-v4-pro` (text only).
    ///
    /// The legacy names `deepseek-chat` and `deepseek-reasoner` were
    /// discontinued on 2026-07-24. `deepseek-v4-flash` and
    /// `deepseek-v4-flash-vision-exp` are still accepted but served by V4.1
    /// Flash; prefer `deepseek-flash`.
    ///
    /// Limits: 1M context, 384K output tokens, for every id (DeepSeek has no
    /// named preset). `deepseek-flash` and `deepseek-v4-pro` get the exact
    /// context window DeepSeek's `/models` reports, 1,048,576, from the
    /// bundled limits.
    pub fn deepseek(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "deepseek".into(),
            base_url: "https://api.deepseek.com".into(),
            reasoning: true,
            context_window: 1_000_000,
            max_tokens: 384_000,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::deepseek()),
        }
        .priced()
    }

    /// Create a new Mistral model config.
    ///
    /// Models: `mistral-large-latest`, `mistral-small-latest`, etc. Generic
    /// limits: 128K context, 4,096 output tokens. Mistral Large 4 has a
    /// preset with its real limits (1M / 32K) —
    /// [`mistral_large_4`](Self::mistral_large_4); prefer it (or [`ModelConfig::preset`]), which sets those too.
    pub fn mistral(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            api: ApiProtocol::OpenAiCompletions,
            provider: "mistral".into(),
            base_url: "https://api.mistral.ai/v1".into(),
            reasoning: false,
            context_window: 128_000,
            max_tokens: 4096,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params: true,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: Some(OpenAiCompat::mistral()),
        }
        .priced()
    }

    /// Create a new Google Generative AI (Gemini) model config.
    ///
    /// Generic limits: 1M context, 8,192 output tokens, reasoning not
    /// marked. Current Gemini models have presets with their real limits
    /// (1,048,576 / 65,536, thinking) — [`gemini_4_carbon`](Self::gemini_4_carbon),
    /// [`gemini_3_8_flash`](Self::gemini_3_8_flash); prefer them (or [`ModelConfig::preset`]), which set those too.
    ///
    /// [`accepts_sampling_params`](Self::accepts_sampling_params) is off for
    /// an id Google documents as ignoring `temperature`, `topP` and `topK`:
    /// Gemini 3.6 and later, and Gemini 3.5 Flash-Lite.
    pub fn google(id: impl Into<String>, name: impl Into<String>) -> Self {
        let id = id.into();
        let accepts_sampling_params = takes_sampling_params(&id);
        Self {
            id,
            name: name.into(),
            api: ApiProtocol::GoogleGenerativeAi,
            provider: "google".into(),
            base_url: "https://generativelanguage.googleapis.com".into(),
            reasoning: false,
            context_window: 1_000_000,
            max_tokens: 8192,
            cost: None, // set by `priced`
            list_priced: false,
            image_input: true,
            accepts_sampling_params,
            headers: HashMap::new(),
            extra_body: serde_json::Map::new(),
            google: None,
            anthropic: None,
            compat: None,
        }
        .priced()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Models with bundled limits and no named preset (#1141's legacy Opus
    /// models): the generic constructor builds them with those limits. A
    /// `limits.json` row is either here or a named preset.
    const LIMITS_WITHOUT_PRESET: &[(&str, &str)] = &[
        ("anthropic", "claude-opus-4-5"),
        ("anthropic", "claude-opus-4-6"),
        ("anthropic", "claude-opus-4-7"),
        ("deepseek", "deepseek-flash"),
        ("deepseek", "deepseek-v4-pro"),
    ];

    /// The presets' rule, at its edges: half the most output, at least 1,
    /// at most 64K.
    #[test]
    fn table_limits_become_config_limits_by_the_presets_rule() {
        assert_eq!(config_limits((200_000, 64_000), 16_000), (200_000, 32_000));
        assert_eq!(
            config_limits((1_000_000, 300_000), 16_000),
            (1_000_000, 64_000)
        );
        assert_eq!(config_limits((10, 1), 16_000), (10, 1));
        // Never below the provider's own default, unless the model's most
        // output is smaller than that default.
        assert_eq!(config_limits((128_000, 4_096), 4_096), (128_000, 4_096));
        assert_eq!(
            config_limits((1_000_000, 384_000), 384_000),
            (1_000_000, 384_000)
        );
        assert_eq!(config_limits((200_000, 8_000), 16_000), (200_000, 8_000));
    }

    /// The provider's own defaults, nothing looked up: what
    /// `has_default_limits` compares against.
    #[test]
    fn an_empty_id_is_left_on_the_provider_defaults() {
        let config = ModelConfig::anthropic("", "");
        assert_eq!(
            (config.context_window, config.max_tokens),
            (200_000, 16_000)
        );
        assert!(config.cost.is_none());
        // Still a first-party config: the defaults it is compared against.
        assert!(config.list_priced);
    }

    /// OpenRouter finds a vendor model with bundled limits, with them.
    #[test]
    fn openrouter_finds_a_model_with_bundled_limits() {
        let legacy = ModelConfig::preset("openrouter", "anthropic/claude-opus-4.6").unwrap();
        assert_eq!(legacy.id, "anthropic/claude-opus-4.6");
        assert_eq!(legacy.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(
            (legacy.context_window, legacy.max_tokens),
            (1_000_000, 64_000)
        );
        assert!(legacy.cost.is_none(), "a gateway bills its own rates");
    }

    /// OpenRouter's DeepSeek ids resolve to DeepSeek's limits, under
    /// OpenRouter's own spellings (#478): they ran on the generic 128K /
    /// 4,096 guess while `deepseek` had no vendor row.
    #[test]
    fn openrouter_finds_deepseek_under_its_own_spellings() {
        for id in [
            "deepseek/deepseek-v4.1-flash",
            "deepseek/deepseek-v4-flash",
            "deepseek/deepseek-v4-pro",
        ] {
            let routed = ModelConfig::preset("openrouter", id).unwrap_or_else(|| panic!("{id}"));
            assert_eq!(routed.id, id, "the id sent is OpenRouter's");
            assert_eq!(routed.provider, "openrouter");
            assert_eq!(routed.api, ApiProtocol::OpenAiCompletions);
            assert_eq!(routed.base_url, OPENROUTER_BASE_URL);
            // DeepSeek's context window; the output asked for is capped at
            // the presets' 64K, not DeepSeek's own 384,000 default.
            assert_eq!(
                (routed.context_window, routed.max_tokens),
                (1_048_576, 64_000),
                "{id}"
            );
            assert!(routed.cost.is_none() && !routed.list_priced, "{id}");
            assert!(routed.compat.is_some(), "{id}");
        }
        // DeepSeek's own spelling of V4.1 Flash is not an OpenRouter id, and
        // a model without limits is still not found.
        for id in [
            "deepseek/deepseek-flash",
            "deepseek/deepseek-v3.2",
            "deepseek/deepseek-v4.1-flash:batch",
            // Exact ids only: a dated snapshot or another case is not found.
            "deepseek/deepseek-v4-pro-0813",
            "deepseek/DeepSeek-V4-Pro",
            "DeepSeek/deepseek-v4-pro",
        ] {
            assert!(ModelConfig::preset("openrouter", id).is_none(), "{id}");
        }
        // Every spelling names a routed vendor and a model with limits.
        for (routed, vendor_id) in OPENROUTER_SPELLINGS {
            let (vendor, _) = routed.split_once('/').unwrap();
            let (_, provider) = OPENROUTER_VENDORS
                .iter()
                .find(|(v, _)| *v == vendor)
                .unwrap_or_else(|| panic!("{routed}: no vendor row"));
            assert!(
                crate::provider::ModelLimits::of(provider, vendor_id).is_some(),
                "{routed} → {provider}/{vendor_id} has no limits"
            );
        }
    }

    /// DeepSeek's own ids take the bundled limits too.
    #[test]
    fn deepseek_ids_take_the_bundled_limits() {
        for id in ["deepseek-flash", "deepseek-v4-pro"] {
            let config = ModelConfig::deepseek(id, id);
            assert_eq!(
                (config.context_window, config.max_tokens),
                (1_048_576, 384_000),
                "{id}"
            );
        }
        // An id without a row keeps the constructor's defaults.
        let other = ModelConfig::deepseek("deepseek-v4-flash", "x");
        assert_eq!(
            (other.context_window, other.max_tokens),
            (1_000_000, 384_000)
        );
    }

    /// A model with no preset takes its limits from the bundled limits —
    /// whether or not any price is installed — and is then not
    /// "on guessed limits"; `max_tokens` is half its most output, at most 64K.
    #[test]
    fn listed_limits_fill_a_model_without_a_preset() {
        for (id, context, max_tokens) in [
            ("claude-opus-4-5", 200_000, 32_000),
            ("claude-opus-4-6", 1_000_000, 64_000),
            ("claude-opus-4-7", 1_000_000, 64_000),
        ] {
            let config = ModelConfig::anthropic(id, id);
            assert_eq!(
                (config.context_window, config.max_tokens),
                (context, max_tokens),
                "{id}"
            );
            assert!(!config.has_default_limits(), "{id}");
            let generic = ModelConfig::generic("anthropic", id).unwrap();
            assert_eq!(generic.context_window, context, "{id}");
        }
        // Not listed: the provider's defaults, and still told apart.
        let unknown = ModelConfig::anthropic("claude-opus-9-9", "x");
        assert_eq!(
            (unknown.context_window, unknown.max_tokens),
            (200_000, 16_000)
        );
        assert!(unknown.has_default_limits());
        // A preset's own limits still win.
        let sonnet = ModelConfig::claude_sonnet_4_6();
        assert_eq!(
            (sonnet.context_window, sonnet.max_tokens),
            (1_000_000, 64_000)
        );
    }

    /// Every row of the bundled `limits.json` is a named preset or one of
    /// `LIMITS_WITHOUT_PRESET`, never both, and the generic constructor
    /// builds it with the row's limits.
    #[test]
    fn every_bundled_limits_row_is_a_preset_or_listed_without_one() {
        let mut seen = 0;
        for (provider, id, limits) in crate::provider::limits::bundled().iter() {
            seen += 1;
            let preset = ModelConfig::has_named_preset(provider, id);
            let exempt = LIMITS_WITHOUT_PRESET.contains(&(provider, id));
            assert!(
                preset != exempt,
                "{provider}/{id}: in ModelConfig::PRESETS = {preset}, in \
                 LIMITS_WITHOUT_PRESET = {exempt}; a limits.json row belongs to a named \
                 preset or to LIMITS_WITHOUT_PRESET (never both)"
            );
            assert_eq!(
                crate::provider::ModelLimits::of(provider, id)
                    .map(|l| (l.context_window, l.max_output)),
                Some(limits),
                "{provider}/{id}"
            );
            let generic = ModelConfig::generic(provider, id)
                .unwrap_or_else(|| panic!("{provider} has no generic constructor"));
            assert_eq!(generic.context_window, limits.0, "{provider}/{id}");
            assert!(!generic.has_default_limits(), "{provider}/{id}");
        }
        assert_eq!(seen, 16);
        for (provider, id) in LIMITS_WITHOUT_PRESET {
            assert!(
                crate::provider::limits::bundled()
                    .get(provider, id)
                    .is_some(),
                "{provider}/{id} is not in limits.json"
            );
        }
    }

    /// Each preset is listed once, and gets exactly the cost a price table
    /// lists for it (here the test fixture, which lists every preset).
    #[test]
    fn every_preset_is_listed_once_and_priced_from_the_table() {
        crate::provider::prices::enable_test_prices();
        let table = crate::provider::prices::test_prices();
        let mut keys = std::collections::HashSet::new();
        for config in ModelConfig::presets() {
            let listed = table.cost(&config.provider, &config.id);
            assert!(
                listed.is_some(),
                "{}/{} is not in tests/fixtures/prices.json",
                config.provider,
                config.id
            );
            assert_eq!(config.cost, listed, "{}/{}", config.provider, config.id);
            assert!(
                keys.insert((config.provider.clone(), config.id.clone())),
                "{}/{} listed twice",
                config.provider,
                config.id
            );
        }
        assert_eq!(keys.len(), 36);
    }

    #[test]
    fn preset_matches_provider_and_id_exactly() {
        for config in ModelConfig::presets() {
            let found = ModelConfig::preset(&config.provider, &config.id).unwrap();
            assert_eq!(
                (
                    found.name,
                    found.api,
                    found.context_window,
                    found.max_tokens
                ),
                (
                    config.name,
                    config.api,
                    config.context_window,
                    config.max_tokens
                )
            );
        }
        let grok = ModelConfig::preset("xai", "grok-4.7").unwrap();
        assert_eq!((grok.context_window, grok.max_tokens), (500_000, 64_000));
        assert_eq!(
            ModelConfig::preset("openai", "gpt-6-sol").unwrap().api,
            ApiProtocol::OpenAiResponses
        );
        assert!(ModelConfig::preset("openai", "GPT-6-Sol").is_none());
        assert!(ModelConfig::preset("opencode-zen", "gpt-6-sol").is_none());
        assert!(ModelConfig::preset("xai", "grok-4.6").is_none());
        assert!(ModelConfig::preset("anthropic", "").is_none());
        // Host spellings stay with their host: no prefix or dot is read at
        // the vendor.
        assert!(ModelConfig::preset("anthropic", "claude-sonnet-4.6").is_none());
        assert!(ModelConfig::preset("anthropic", "anthropic.claude-sonnet-4-6").is_none());
        assert!(ModelConfig::preset("anthropic", "us.anthropic.claude-sonnet-4-6").is_none());
        assert!(ModelConfig::preset("anthropic", "anthropic/claude-sonnet-4.6").is_none());
    }

    #[test]
    fn bedrock_preset_reads_inference_profile_ids() {
        crate::provider::prices::enable_test_prices();
        let vendor = ModelConfig::claude_sonnet_4_6();
        for prefix in [
            "", "global.", "us.", "us-gov.", "eu.", "apac.", "jp.", "au.", "ca.", "in.",
        ] {
            let id = format!("{prefix}anthropic.claude-sonnet-4-6");
            let config = ModelConfig::preset("bedrock", &id).unwrap_or_else(|| panic!("{id}"));
            assert_eq!(config.id, id);
            assert_eq!(config.name, vendor.name);
            assert_eq!(config.api, ApiProtocol::BedrockConverseStream);
            assert_eq!(config.provider, "bedrock");
            assert_eq!(config.base_url, BEDROCK_PRESET_BASE_URL);
            assert_eq!(
                (config.context_window, config.max_tokens, config.reasoning),
                (vendor.context_window, vendor.max_tokens, vendor.reasoning)
            );
            // Bedrock bills its own rates (and more on regional profiles):
            // never Anthropic's, even while Anthropic's are installed.
            assert!(vendor.cost.is_some());
            assert!(config.cost.is_none(), "{id}");
            assert!(!config.list_priced);
            assert!(config.clone().reprice().cost.is_none(), "{id}");
            // `with_prices` applies to gateways; this table has no
            // `bedrock` keys, so it must not borrow Anthropic's entry.
            let table = crate::provider::prices::test_prices();
            assert!(config.clone().with_prices(&table).cost.is_none(), "{id}");
            assert!(config.anthropic.is_none() && config.compat.is_none());
            assert!(config.google.is_none());
        }
        // Haiku 4.5 is the one id with a date and version on Bedrock.
        let haiku =
            ModelConfig::preset("bedrock", "global.anthropic.claude-haiku-4-5-20251001-v1:0")
                .unwrap();
        assert_eq!((haiku.context_window, haiku.max_tokens), (200_000, 32_000));
        assert_eq!(haiku.id, "global.anthropic.claude-haiku-4-5-20251001-v1:0");
        // Opus 4.6 and 4.5 carry a version on Bedrock, and have no named
        // preset: their limits come from the bundled limits (#460).
        for (id, limits) in [
            ("anthropic.claude-opus-4-7", (1_000_000, 64_000)),
            ("eu.anthropic.claude-opus-4-6-v1", (1_000_000, 64_000)),
            (
                "global.anthropic.claude-opus-4-5-20251101-v1:0",
                (200_000, 32_000),
            ),
        ] {
            let config = ModelConfig::preset("bedrock", id).unwrap();
            assert_eq!((config.context_window, config.max_tokens), limits, "{id}");
            assert_eq!(config.id, id);
            assert_eq!(config.api, ApiProtocol::BedrockConverseStream);
            assert!(config.cost.is_none() && !config.list_priced, "{id}");
            assert!(config.anthropic.is_none(), "{id}");
        }
        // Fable 5.2 is the Anthropic id.
        let fable = ModelConfig::preset("bedrock", "global.anthropic.claude-fable-5-2").unwrap();
        assert_eq!(
            (fable.context_window, fable.max_tokens),
            (1_000_000, 64_000)
        );
        // Every row names a preset, or a model with bundled limits.
        for (bedrock, anthropic) in BEDROCK_CLAUDE_IDS {
            let preset = ModelConfig::preset("anthropic", anthropic)
                .or_else(|| {
                    assert!(
                        LIMITS_WITHOUT_PRESET.contains(&("anthropic", anthropic)),
                        "{anthropic}"
                    );
                    ModelConfig::generic("anthropic", anthropic)
                })
                .unwrap();
            let on_bedrock =
                ModelConfig::preset("bedrock", &format!("us.anthropic.{bedrock}")).unwrap();
            assert_eq!(
                on_bedrock.context_window, preset.context_window,
                "{bedrock}"
            );
            assert_eq!(on_bedrock.max_tokens, preset.max_tokens, "{bedrock}");
        }
    }

    #[test]
    fn bedrock_anthropic_id_names_the_anthropic_model() {
        for prefix in [
            "", "global.", "us.", "us-gov.", "eu.", "apac.", "jp.", "au.", "ca.", "in.",
        ] {
            let id = format!("{prefix}anthropic.claude-sonnet-4-6");
            assert_eq!(
                ModelConfig::bedrock_anthropic_id(&id).as_deref(),
                Some("claude-sonnet-4-6"),
                "{id}"
            );
        }
        // Bedrock's own spelling of Haiku 4.5, without a profile.
        assert_eq!(
            ModelConfig::bedrock_anthropic_id("anthropic.claude-haiku-4-5-20251001-v1:0")
                .as_deref(),
            Some("claude-haiku-4-5")
        );
        // Every Bedrock id the preset knows: the Anthropic id is the preset's.
        for (bedrock, anthropic) in BEDROCK_CLAUDE_IDS {
            let id = format!("global.anthropic.{bedrock}");
            assert_eq!(
                ModelConfig::bedrock_anthropic_id(&id).as_deref(),
                Some(*anthropic),
                "{id}"
            );
            assert!(ModelConfig::preset("bedrock", &id).is_some(), "{id}");
            // A named preset, or bundled limits.
            assert!(
                ModelConfig::preset("anthropic", anthropic).is_some()
                    || crate::provider::limits::bundled()
                        .get("anthropic", anthropic)
                        .is_some(),
                "{anthropic}"
            );
        }
        // The versioned Bedrock ids of the table-only Opus models.
        for (id, anthropic) in [
            ("us.anthropic.claude-opus-4-6-v1", "claude-opus-4-6"),
            ("anthropic.claude-opus-4-5-20251101-v1:0", "claude-opus-4-5"),
            ("jp.anthropic.claude-opus-4-7", "claude-opus-4-7"),
        ] {
            assert_eq!(
                ModelConfig::bedrock_anthropic_id(id).as_deref(),
                Some(anthropic)
            );
        }
    }

    #[test]
    fn bedrock_preset_refuses_near_misses() {
        for id in [
            "",
            "us.",
            "anthropic.",
            "claude-sonnet-4-6",
            "anthropic.claude-sonnet-4.6",
            "anthropic.claude-sonnet-4-6-v1:0",
            "anthropic.claude-sonnet-4-6 ",
            "US.anthropic.claude-sonnet-4-6",
            "xx.anthropic.claude-sonnet-4-6",
            "us.us.anthropic.claude-sonnet-4-6",
            "us.global.anthropic.claude-sonnet-4-6",
            "anthropic.us.claude-sonnet-4-6",
            "Anthropic.claude-sonnet-4-6",
            "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-sonnet-4-6",
            "arn:aws:bedrock:us-east-1::foundation-model/anthropic.claude-sonnet-4-6",
            // Mantle's spelling of Haiku 4.5, not the bedrock-runtime one.
            "anthropic.claude-haiku-4-5",
            "us.anthropic.claude-haiku-4-5-20251001-v2:0",
            // Opus 4.6 is `-v1` on Bedrock, Opus 4.5 dated with `-v1:0`.
            "us.anthropic.claude-opus-4-6",
            "us.anthropic.claude-opus-4-6-v1:0",
            "us.anthropic.claude-opus-4-5",
            "us.anthropic.claude-opus-4-5-20251101",
            "us.anthropic.claude-opus-4-7-v1",
            // No preset and no limits in the table.
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
            // Haiku 4.5's Bedrock id, almost.
            "global.anthropic.claude-haiku-4-5-20251001",
            "us.anthropic.claude-haiku-4-5-20251001-v1",
            "us.anthropic.claude-haiku-4-5-20251002-v1:0",
            "us.claude-sonnet-4-6",
            "us.amazon.nova-pro-v1:0",
            "us.meta.llama4-maverick-17b-instruct-v1:0",
            "openai.gpt-oss-120b-1:0",
        ] {
            assert!(ModelConfig::preset("bedrock", id).is_none(), "{id:?}");
            assert_eq!(ModelConfig::bedrock_anthropic_id(id), None, "{id:?}");
        }
        // Only the provider name `bedrock` reads Bedrock ids.
        assert!(ModelConfig::preset("aws-bedrock", "us.anthropic.claude-sonnet-4-6").is_none());
        assert!(ModelConfig::preset("Bedrock", "us.anthropic.claude-sonnet-4-6").is_none());
        assert!(ModelConfig::generic("bedrock", "us.anthropic.claude-sonnet-4-6").is_none());
    }

    #[test]
    fn openrouter_preset_reads_vendor_slash_id() {
        crate::provider::prices::enable_test_prices();
        for (id, vendor) in [
            (
                "anthropic/claude-sonnet-4.6",
                ModelConfig::claude_sonnet_4_6(),
            ),
            ("anthropic/claude-sonnet-5", ModelConfig::claude_sonnet_5()),
            (
                "anthropic/claude-haiku-4.5",
                ModelConfig::claude_haiku_4_5(),
            ),
            (
                "anthropic/claude-fable-5.1",
                ModelConfig::claude_fable_5_1(),
            ),
            (
                "anthropic/claude-fable-5.2",
                ModelConfig::claude_fable_5_2(),
            ),
            ("openai/gpt-6-sol", ModelConfig::gpt_6_sol()),
            ("openai/gpt-5.5", ModelConfig::gpt_5_5()),
            ("google/gemini-3.6-flash", ModelConfig::gemini_3_6_flash()),
            ("x-ai/grok-4.7", ModelConfig::grok_4_7()),
            ("z-ai/glm-5.3-flashx", ModelConfig::glm_5_3_flashx()),
            (
                "qwen/qwen3.8-omni-flash",
                ModelConfig::qwen_3_8_omni_flash(),
            ),
        ] {
            let config = ModelConfig::preset("openrouter", id).unwrap_or_else(|| panic!("{id}"));
            assert_eq!(config.id, id);
            assert_eq!(config.name, vendor.name);
            assert_eq!(config.provider, "openrouter");
            assert_eq!(config.api, ApiProtocol::OpenAiCompletions);
            assert_eq!(config.base_url, OPENROUTER_BASE_URL);
            assert_eq!(
                config.compat.as_ref().map(|c| c.max_tokens_field),
                Some(OpenAiCompat::openrouter().max_tokens_field)
            );
            assert_eq!(
                (config.context_window, config.max_tokens, config.reasoning),
                (vendor.context_window, vendor.max_tokens, vendor.reasoning),
                "{id}"
            );
            // A gateway: never the vendor's list price.
            assert!(vendor.cost.is_some(), "{id}");
            assert!(config.cost.is_none(), "{id}");
            assert!(!config.list_priced);
            assert!(config.anthropic.is_none() && config.google.is_none());
            assert!(config.clone().reprice().cost.is_none(), "{id}");
            let table = crate::provider::prices::test_prices();
            assert!(config.with_prices(&table).cost.is_none(), "{id}");
        }
        // Every Claude preset is reachable by its OpenRouter spelling.
        for (provider, id, _) in ModelConfig::PRESETS {
            if *provider == "anthropic" {
                let routed = format!("anthropic/{}", openrouter_claude_id(id));
                let config = ModelConfig::preset("openrouter", &routed)
                    .unwrap_or_else(|| panic!("{routed}"));
                // The row it resolves to is this preset, not another whose
                // spelling collapses to the same OpenRouter id.
                assert_eq!(
                    config.name,
                    ModelConfig::preset("anthropic", id).unwrap().name,
                    "{routed}"
                );
            }
        }
    }

    #[test]
    fn openrouter_preset_refuses_near_misses() {
        for id in [
            "",
            "anthropic/",
            "/claude-sonnet-4.6",
            "claude-sonnet-4.6",
            // Anthropic's own spelling is not OpenRouter's.
            "anthropic/claude-sonnet-4-6",
            "anthropic/claude-haiku-4-5",
            "anthropic/claude-sonnet-4.6:batch",
            "anthropic/claude-sonnet-4.6 ",
            "anthropic/claude-4.6-sonnet-20260217",
            "anthropic/claude-sonnet-4..6",
            "anthropic/claude-sonnet.4.6",
            // Retired: neither a preset nor a table row (#1141).
            "anthropic/claude-opus-4.1",
            "Anthropic/claude-sonnet-4.6",
            "openai/GPT-6-Sol",
            "openai/gpt-6-sol:batch",
            "openai/gpt-6-sol-pro",
            // Vendor names as yoagent spells them, not OpenRouter.
            "xai/grok-4.7",
            "zai/glm-5.3",
            "x-ai/grok-4.6",
            "google/gemini-3.8-flash/extra",
            "mistralai/mistral-large-4-0",
            "mistral/mistral-large-4",
            "meta/muse-spark-1.3",
            "qwen/qwen3.8-max-0902",
            // A preset OpenRouter lists only as dated snapshots.
            "qwen/qwen3.8-max",
            "openrouter/auto",
        ] {
            assert!(ModelConfig::preset("openrouter", id).is_none(), "{id:?}");
        }
        assert!(ModelConfig::generic("openrouter", "x-ai/grok-4.7").is_none());
    }

    #[test]
    fn openrouter_claude_spelling() {
        for (anthropic, openrouter) in [
            ("claude-sonnet-4-6", "claude-sonnet-4.6"),
            ("claude-haiku-4-5", "claude-haiku-4.5"),
            ("claude-fable-5-1", "claude-fable-5.1"),
            ("claude-opus-5", "claude-opus-5"),
            ("claude-sonnet-5", "claude-sonnet-5"),
            ("claude-x", "claude-x"),
            ("claude-3-5-sonnet", "claude-3-5-sonnet"),
        ] {
            assert_eq!(openrouter_claude_id(anthropic), openrouter, "{anthropic}");
        }
    }

    #[test]
    fn preset_table_keys_match_their_constructors() {
        for (provider, id, preset) in ModelConfig::PRESETS {
            let config = preset();
            assert_eq!(
                (config.provider.as_str(), config.id.as_str()),
                (*provider, *id)
            );
            assert!(
                config.list_priced,
                "{provider}/{id} is not built by a pricing constructor"
            );
        }
    }

    #[test]
    fn generic_never_returns_a_preset() {
        let grok = ModelConfig::generic("xai", "grok-4.7").unwrap();
        assert_eq!(
            grok.context_window,
            ModelConfig::xai("grok-4.7", "x").context_window
        );
        assert_ne!(grok.context_window, ModelConfig::grok_4_7().context_window);
        // OpenAI: reasoning ids go to the Responses API, the others to Chat
        // Completions.
        for (id, api) in [
            ("gpt-6.2-sol", ApiProtocol::OpenAiResponses),
            ("o5-mini", ApiProtocol::OpenAiResponses),
            ("gpt-4o", ApiProtocol::OpenAiCompletions),
            ("gpt-5-chat-latest", ApiProtocol::OpenAiCompletions),
        ] {
            let config = ModelConfig::generic("openai", id).unwrap();
            assert_eq!(config.api, api, "{id}");
            assert_eq!((config.id.as_str(), config.name.as_str()), (id, id));
        }
        // Every provider a first-party constructor serves has its arm.
        for provider in crate::provider::PRICED_PROVIDERS {
            let config = ModelConfig::generic(provider, "some-model").unwrap();
            assert_eq!(config.provider, *provider);
            assert_eq!(config.id, "some-model");
            assert!(config.list_priced, "{provider}");
        }
        for provider in [
            "ollama",
            "local",
            "opencode-zen",
            "mock",
            "OpenAI",
            "openai_responses",
            "",
        ] {
            assert!(ModelConfig::generic(provider, "m").is_none(), "{provider}");
        }
    }

    #[test]
    fn meta_preset_matches_launch_specs() {
        crate::provider::prices::enable_test_prices();
        let mc = ModelConfig::meta("muse-spark-1.1", "Muse Spark 1.1");
        assert_eq!(mc.provider, "meta");
        assert_eq!(mc.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(mc.base_url, "https://api.meta.ai/v1");
        assert_eq!(mc.context_window, 1_048_576);
        assert_eq!(mc.max_tokens, 131_072);
        assert!(mc.cost.as_ref().unwrap().is_configured());
        assert_eq!(mc.cost.as_ref().unwrap().input_per_million, 1.25);
        assert_eq!(mc.cost.as_ref().unwrap().output_per_million, 4.25);
        // Meta documents a cached-input rate; cache writes carry no extra
        // charge, so they bill at the input rate.
        assert_eq!(mc.cost.as_ref().unwrap().cache_read_per_million, 0.15);
        assert_eq!(mc.cost.as_ref().unwrap().cache_write_per_million, 1.25);
        let compat = mc.compat.expect("compat flags set");
        assert!(matches!(
            compat.max_tokens_field,
            MaxTokensField::MaxCompletionTokens
        ));
        // Documented in Meta's chat-completions schemas.
        assert!(compat.supports_reasoning_effort);
        assert!(compat.supports_usage_in_streaming);
    }

    #[test]
    fn test_model_config_anthropic() {
        let config = ModelConfig::anthropic("claude-sonnet-5", "Claude Sonnet 5");
        assert_eq!(config.api, ApiProtocol::AnthropicMessages);
        assert_eq!(config.provider, "anthropic");
        assert_eq!(config.base_url, "https://api.anthropic.com/v1");
        assert!(config.compat.is_none());
        // The Claude options are inferred from the id.
        let compat = config.anthropic.expect("inferred from the id");
        assert!(compat.adaptive_thinking && compat.native_structured_output);
        // Haiku 4.5 rejects adaptive thinking: a bare config must not send it.
        let haiku = ModelConfig::anthropic("claude-haiku-4-5", "Haiku 4.5")
            .anthropic
            .unwrap();
        assert!(!haiku.adaptive_thinking && haiku.native_structured_output);
    }

    #[test]
    fn effort_clamp_warning_dedupes_per_model_and_kind() {
        // Unique ids: the set is process-global and shared with other tests.
        let a = "dedupe-test-model-a";
        let b = "dedupe-test-model-b";
        assert!(first_effort_clamp(a, 0), "first clamp for a model warns");
        assert!(!first_effort_clamp(a, 0), "the same clamp again does not");
        assert!(first_effort_clamp(a, 2), "another clamp kind still warns");
        assert!(!first_effort_clamp(a, 2));
        assert!(
            first_effort_clamp(b, 0),
            "another model's same clamp still warns"
        );
        assert!(!first_effort_clamp(b, 0));
        assert!(first_effort_clamp(a, 1));
        assert!(!first_effort_clamp(a, 0) && !first_effort_clamp(a, 1));
    }

    /// #502: the public effort methods, value by value — not through a
    /// request builder, which calls them.
    #[test]
    fn effort_ladders_by_value() {
        use ReasoningEffortCeiling as C;
        use ThinkingLevel::{High, Low, Max, Medium, Minimal, Off, XHigh};
        let levels = [Off, Minimal, Low, Medium, High, XHigh, Max];
        let low_to_high = [None, Some("low"), Some("low"), Some("medium"), Some("high")];
        // (ceiling, what XHigh is sent as, what Max is sent as)
        for (ceiling, xhigh, max) in [
            (C::High, "high", "high"),
            (C::XHigh, "xhigh", "xhigh"),
            (C::Max, "xhigh", "max"),
        ] {
            let mut want = low_to_high.to_vec();
            want.extend([Some(xhigh), Some(max)]);

            // The ceiling ladder: Responses and Azure always; Chat
            // Completions when the config sends an effort.
            let mut compat = OpenAiCompat::openai();
            compat.max_reasoning_effort = ceiling;
            assert!(compat.supports_reasoning_effort && !compat.supports_thinking_control);
            assert_eq!(levels.map(|l| compat.responses_effort(l)).to_vec(), want);
            assert_eq!(levels.map(|l| compat.chat_effort(l)).to_vec(), want);

            // No effort support: Chat Completions sends nothing, the
            // Responses ladder is unaffected.
            let plain = OpenAiCompat {
                max_reasoning_effort: ceiling,
                ..OpenAiCompat::default()
            };
            assert_eq!(levels.map(|l| plain.responses_effort(l)).to_vec(), want);
            assert_eq!(levels.map(|l| plain.chat_effort(l)), [None; 7]);

            // The DeepSeek-style ladder ignores the ceiling: `XHigh` is
            // `high`, only `Max` is `max`.
            let mut deepseek = OpenAiCompat::deepseek();
            deepseek.max_reasoning_effort = ceiling;
            let mut deepseek_want = low_to_high.to_vec();
            deepseek_want.extend([Some("high"), Some("max")]);
            assert_eq!(
                levels.map(|l| deepseek.chat_effort(l)).to_vec(),
                deepseek_want
            );
        }
    }

    #[test]
    fn effort_clamps_are_detected_exactly() {
        use ReasoningEffortCeiling as C;
        let at = |ceiling| OpenAiCompat {
            max_reasoning_effort: ceiling,
            ..OpenAiCompat::openai()
        };
        let levels = [
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::XHigh,
            ThinkingLevel::Max,
        ];
        for ceiling in [C::High, C::XHigh, C::Max] {
            for level in levels {
                let clamped = at(ceiling)
                    .openai_reasoning_effort("test-model", level)
                    .and_then(|sent| effort_clamp_slot(level, sent))
                    .is_some();
                // A clamp is exactly: the level asks for a rung above the
                // ceiling. Minimal → low is a renaming, not a clamp.
                let expected = matches!(
                    (level, ceiling),
                    (ThinkingLevel::XHigh, C::High) | (ThinkingLevel::Max, C::High | C::XHigh)
                );
                assert_eq!(clamped, expected, "{level:?} at {ceiling:?}");
            }
        }
    }

    #[test]
    fn an_effort_clamp_is_reported_once_per_model_and_kind() {
        // The warning itself is asserted in tests/effort_clamp_log_test.rs
        // (its own binary: a log assertion needs the process's subscriber).
        let slot = effort_clamp_slot(ThinkingLevel::XHigh, "high").expect("a clamp");
        assert!(first_effort_clamp("clamp-once-model-a", slot));
        assert!(
            !first_effort_clamp("clamp-once-model-a", slot),
            "once per model"
        );
        assert!(first_effort_clamp("clamp-once-model-b", slot), "per model");
        let other = effort_clamp_slot(ThinkingLevel::Max, "high").expect("a clamp");
        assert_ne!(slot, other);
        assert!(first_effort_clamp("clamp-once-model-a", other), "per kind");
        assert_eq!(
            effort_clamp_slot(ThinkingLevel::High, "high"),
            None,
            "no clamp"
        );
    }

    #[test]
    fn test_cost_usd() {
        let cost = CostConfig {
            input_per_million: 3.0,
            output_per_million: 15.0,
            cache_read_per_million: 0.3,
            cache_write_per_million: 3.75,
            ..Default::default()
        };
        let usage = crate::types::Usage {
            input: 1_000_000,
            output: 100_000,
            cache_read: 2_000_000,
            cache_write: 400_000,
            total_tokens: 0,
        };
        // 3.0 + 1.5 + 0.6 + 1.5 = 6.6
        assert!((cost.cost_usd(&usage) - 6.6).abs() < 1e-9);
        // zero rates (default) => zero cost
        assert_eq!(CostConfig::default().cost_usd(&usage), 0.0);
        assert_eq!(CostConfig::new(0.0, 0.0).cost_usd(&usage), 0.0);
    }

    #[test]
    fn zero_cache_rates_bill_at_the_input_rate() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        // Unset cache rates: cache tokens bill as input ($2/M).
        let bare = CostConfig::new(2.0, 8.0);
        assert!(close(bare.cost_usd(&usage(0, 500_000, 0, 0)), 1.0));
        assert!(close(bare.cost_usd(&usage(0, 0, 500_000, 0)), 1.0));
        // Near-miss: an explicit rate is used as-is, each field independently.
        let read_only = CostConfig::new(2.0, 8.0).with_cache_read(0.2);
        assert!(close(read_only.cost_usd(&usage(0, 500_000, 0, 0)), 0.1));
        assert!(close(read_only.cost_usd(&usage(0, 0, 500_000, 0)), 1.0));
        let write_only = CostConfig::new(2.0, 8.0).with_cache_write(2.5);
        assert!(close(write_only.cost_usd(&usage(0, 0, 100_000, 0)), 0.25));
        assert!(close(write_only.cost_usd(&usage(0, 100_000, 0, 0)), 0.2));
        // Tiers fall back to the tier's own input rate, not the base cache
        // rate and not the base input rate.
        let tiered = CostConfig::new(2.0, 8.0)
            .with_cache_read(0.2)
            .with_cache_write(2.5)
            .with_context_tier(ContextTier::new(100_000, 4.0, 12.0));
        let m = 1_000_000;
        assert!(close(tiered.cost_usd(&usage(0, m, 0, 0)), 4.0));
        assert!(close(tiered.cost_usd(&usage(0, 0, m, 0)), 4.0));
        // Below the threshold the base cache rates still apply.
        assert!(close(tiered.cost_usd(&usage(0, 50_000, 0, 0)), 0.01));
        // A tier with its own cache rates keeps them.
        let tier_rates = CostConfig::new(2.0, 8.0).with_context_tier(
            ContextTier::new(100_000, 4.0, 12.0)
                .with_cache_read(0.4)
                .with_cache_write(5.0),
        );
        assert!(close(tier_rates.cost_usd(&usage(0, m, 0, 0)), 0.4));
        assert!(close(tier_rates.cost_usd(&usage(0, 0, m, 0)), 5.0));
        // Fully free stays free, in every band.
        let free = CostConfig::new(0.0, 0.0).with_context_tier(ContextTier::new(100_000, 0.0, 0.0));
        assert_eq!(free.cost_usd(&usage(10, m, m, 10)), 0.0);
        assert_eq!(free.cost_usd(&usage(10, 10, 10, 10)), 0.0);
    }

    #[test]
    fn test_new_generation_presets() {
        crate::provider::prices::enable_test_prices();
        let fable = ModelConfig::claude_fable_5();
        assert_eq!(fable.id, "claude-fable-5");
        assert_eq!(fable.api, ApiProtocol::AnthropicMessages);
        assert_eq!(fable.context_window, 1_000_000);
        assert_eq!(fable.cost.as_ref().unwrap().input_per_million, 10.0);
        assert_eq!(fable.cost.as_ref().unwrap().output_per_million, 50.0);

        // Fable 5.1 differs from Fable 5 in exactly one rate: cache hits at
        // 0.025x input rather than 0.1x (#170).
        let fable_5_1 = ModelConfig::claude_fable_5_1();
        assert_eq!(fable_5_1.id, "claude-fable-5-1");
        assert_eq!(fable_5_1.api, ApiProtocol::AnthropicMessages);
        assert_eq!(fable_5_1.context_window, 1_000_000);
        assert_eq!(fable_5_1.max_tokens, 64_000);
        let (c51, c5) = (fable_5_1.cost.unwrap(), fable.cost.unwrap());
        assert_eq!(c51.input_per_million, 10.0);
        assert_eq!(c51.output_per_million, 50.0);
        assert_eq!(c51.cache_write_per_million, 12.5);
        assert_eq!(c51.cache_read_per_million, 0.25);
        assert_eq!(c5.cache_read_per_million, 1.0);
        assert_eq!(c51.input_per_million, c5.input_per_million);
        assert_eq!(c51.output_per_million, c5.output_per_million);
        assert_eq!(c51.cache_write_per_million, c5.cache_write_per_million);

        // Fable 5.2: cheaper in every column, cache hits still 0.025x input
        // (#456). A prefix match onto Fable 5 would bill it 25% high on
        // input and output and 5x high on cache reads.
        let fable_5_2 = ModelConfig::claude_fable_5_2();
        assert_eq!(fable_5_2.id, "claude-fable-5-2");
        assert_eq!(fable_5_2.name, "Claude Fable 5.2");
        assert_eq!(fable_5_2.api, ApiProtocol::AnthropicMessages);
        assert_eq!(fable_5_2.context_window, 1_000_000);
        assert_eq!(fable_5_2.max_tokens, 64_000);
        assert!(!fable_5_2.accepts_sampling_params);
        let compat = fable_5_2.anthropic.clone().unwrap();
        assert!(compat.native_structured_output && compat.adaptive_thinking);
        let c52 = fable_5_2.cost.unwrap();
        assert_eq!(c52.input_per_million, 8.0);
        assert_eq!(c52.output_per_million, 40.0);
        assert_eq!(c52.cache_write_per_million, 10.0);
        assert_eq!(c52.cache_read_per_million, 0.2);
        assert!(c52.context_tiers.is_empty());

        // Opus 5.5: cheaper than Opus 5 in every column, and cache hits at
        // 0.05x input rather than 0.1x.
        let opus_5_5 = ModelConfig::claude_opus_5_5();
        assert_eq!(opus_5_5.id, "claude-opus-5-5");
        assert_eq!(opus_5_5.name, "Claude Opus 5.5");
        assert_eq!(opus_5_5.api, ApiProtocol::AnthropicMessages);
        assert_eq!(opus_5_5.context_window, 1_000_000);
        assert_eq!(opus_5_5.max_tokens, 64_000);
        let c55 = opus_5_5.cost.as_ref().unwrap();
        assert_eq!(c55.input_per_million, 4.0);
        assert_eq!(c55.output_per_million, 20.0);
        assert_eq!(c55.cache_read_per_million, 0.2);
        assert_eq!(c55.cache_write_per_million, 5.0);
        let compat = opus_5_5.anthropic.as_ref().unwrap();
        assert!(compat.adaptive_thinking);
        assert!(!compat.bearer_auth);
        assert!(compat.native_structured_output);

        let opus_5 = ModelConfig::claude_opus_5();
        assert_eq!(opus_5.id, "claude-opus-5");
        assert_eq!(opus_5.api, ApiProtocol::AnthropicMessages);
        assert_eq!(opus_5.context_window, 1_000_000);
        assert_eq!(opus_5.max_tokens, 64_000);
        assert_eq!(opus_5.cost.as_ref().unwrap().input_per_million, 5.0);
        assert_eq!(opus_5.cost.as_ref().unwrap().output_per_million, 25.0);
        // Derived rates: cache reads bill at 0.1x input, writes at 1.25x.
        assert_eq!(opus_5.cost.as_ref().unwrap().cache_read_per_million, 0.5);
        assert_eq!(opus_5.cost.as_ref().unwrap().cache_write_per_million, 6.25);

        let opus = ModelConfig::claude_opus_4_8();
        assert_eq!(opus.id, "claude-opus-4-8");
        assert_eq!(opus.context_window, 1_000_000);
        assert_eq!(opus.cost.as_ref().unwrap().input_per_million, 5.0);

        let sonnet = ModelConfig::claude_sonnet_5();
        assert_eq!(sonnet.id, "claude-sonnet-5");
        assert_eq!(sonnet.cost.as_ref().unwrap().output_per_million, 10.0);

        let haiku = ModelConfig::claude_haiku_4_5();
        assert_eq!(haiku.id, "claude-haiku-4-5");
        assert_eq!(haiku.context_window, 200_000);

        let gpt = ModelConfig::gpt_5_5();
        assert_eq!(gpt.id, "gpt-5.5");
        assert_eq!(gpt.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(gpt.context_window, 1_000_000);
        assert_eq!(gpt.cost.as_ref().unwrap().output_per_million, 30.0);
        let compat = gpt.compat.as_ref().unwrap();
        assert_eq!(compat.max_reasoning_effort, ReasoningEffortCeiling::XHigh);
        // The rest of the compat is native OpenAI's, unchanged.
        assert!(compat.supports_reasoning_effort && compat.supports_prompt_cache_key);
        assert_eq!(compat.max_tokens_field, MaxTokensField::MaxCompletionTokens);
    }

    #[test]
    fn gpt_6_presets() {
        crate::provider::prices::enable_test_prices();
        for (mc, id) in [
            (ModelConfig::gpt_6_astra(), "gpt-6-astra"),
            (ModelConfig::gpt_6_sol(), "gpt-6-sol"),
            (ModelConfig::gpt_6_1_sol(), "gpt-6.1-sol"),
            (ModelConfig::gpt_6_1_terra(), "gpt-6.1-terra"),
            (ModelConfig::gpt_6_luna(), "gpt-6-luna"),
        ] {
            assert_eq!(mc.id, id);
            // Tool calling on GPT-6 needs Responses (Chat Completions refuses
            // it on Astra, and allows it only at effort `none` on Sol/Luna).
            assert_eq!(mc.api, ApiProtocol::OpenAiResponses, "{id}");
            assert_eq!(mc.provider, "openai");
            assert_eq!(mc.base_url, "https://api.openai.com/v1");
            assert!(mc.reasoning);
            assert_eq!(mc.context_window, 1_050_000);
            assert!(mc.max_tokens <= 128_000);
            let compat = mc.compat.as_ref().unwrap();
            assert_eq!(compat.max_reasoning_effort, ReasoningEffortCeiling::Max);
            let tiers = &mc.cost.as_ref().unwrap().context_tiers;
            assert_eq!(tiers.len(), 1, "{id}");
            assert_eq!(tiers[0].above_prompt_tokens, 272_000);
        }
    }

    /// `openai_responses` infers `reasoning` from the id: with encrypted
    /// reasoning on, the request asks for it only for a reasoning model, and
    /// a non-reasoning model rejects that with a 400.
    #[test]
    fn openai_responses_infers_reasoning_from_the_id() {
        for id in [
            "gpt-4o",
            "gpt-4o-mini",
            "gpt-4.1",
            "gpt-4.1-nano",
            "gpt-4-turbo",
            "gpt-3.5-turbo",
            "chatgpt-4o-latest",
            "gpt-5-chat-latest",
            "GPT-4o",
            "openai/gpt-4.1",
        ] {
            assert!(!ModelConfig::openai_responses(id, id).reasoning, "{id}");
        }
        for id in [
            "o1",
            "o3",
            "o3-pro",
            "o4-mini",
            "gpt-5",
            "gpt-5-mini",
            "gpt-5-codex",
            "gpt-5.5",
            "gpt-6-sol",
            "codex-mini-latest",
            "some-future-model",
        ] {
            assert!(ModelConfig::openai_responses(id, id).reasoning, "{id}");
        }
        assert!(ModelConfig::gpt_5_5().reasoning);
    }

    fn usage(input: u64, cache_read: u64, cache_write: u64, output: u64) -> crate::types::Usage {
        crate::types::Usage {
            input,
            output,
            cache_read,
            cache_write,
            total_tokens: input + output + cache_read + cache_write,
        }
    }

    /// Every rate of every band, checked by pricing one million tokens of
    /// each kind, against the test fixture's per-1M rates.
    #[test]
    fn gpt_6_rates_per_band() {
        crate::provider::prices::enable_test_prices();
        // (preset, short in/cached/write/out, long in/cached/write/out)
        type Band = [f64; 4];
        let cases: [(ModelConfig, Band, Band); 3] = [
            (
                ModelConfig::gpt_6_astra(),
                [10.0, 1.0, 12.5, 50.0],
                [20.0, 2.0, 25.0, 75.0],
            ),
            (
                ModelConfig::gpt_6_sol(),
                [2.0, 0.2, 2.5, 10.0],
                [4.0, 0.4, 5.0, 15.0],
            ),
            (
                ModelConfig::gpt_6_luna(),
                [0.1, 0.01, 0.125, 0.5],
                [0.2, 0.02, 0.25, 0.75],
            ),
        ];
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        for (mc, short, long) in cases {
            let cost = mc.cost.as_ref().unwrap();
            // Short band: 100K of one kind, scaled to per-1M.
            let per_m = |u| cost.cost_usd(&u) * 10.0;
            assert!(close(per_m(usage(100_000, 0, 0, 0)), short[0]), "{}", mc.id);
            assert!(close(per_m(usage(0, 100_000, 0, 0)), short[1]), "{}", mc.id);
            assert!(close(per_m(usage(0, 0, 100_000, 0)), short[2]), "{}", mc.id);
            assert!(close(per_m(usage(0, 0, 0, 100_000)), short[3]), "{}", mc.id);
            // Long band: a 1M-token prompt of one kind.
            let m = 1_000_000;
            assert!(
                close(cost.cost_usd(&usage(m, 0, 0, 0)), long[0]),
                "{}",
                mc.id
            );
            assert!(
                close(cost.cost_usd(&usage(0, m, 0, 0)), long[1]),
                "{}",
                mc.id
            );
            assert!(
                close(cost.cost_usd(&usage(0, 0, m, 0)), long[2]),
                "{}",
                mc.id
            );
            assert!(
                close(
                    cost.cost_usd(&usage(300_000, 0, 0, m)),
                    0.3 * long[0] + long[3]
                ),
                "{}",
                mc.id
            );
            // The threshold is exclusive: exactly 272K stays short.
            assert!(
                close(cost.cost_usd(&usage(272_000, 0, 0, 0)), 0.272 * short[0]),
                "{}",
                mc.id
            );
        }
    }

    #[test]
    fn gpt_5_5_long_band() {
        crate::provider::prices::enable_test_prices();
        let cost = ModelConfig::gpt_5_5().cost.unwrap();
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        // Short band unchanged: $5 in, $0.50 cached, $30 out, no cache-write charge.
        assert!(close(cost.cost_usd(&usage(200_000, 0, 0, 0)), 1.0));
        assert!(close(cost.cost_usd(&usage(0, 200_000, 0, 0)), 0.1));
        assert!(close(cost.cost_usd(&usage(0, 0, 0, 100_000)), 3.0));
        assert!(close(cost.cost_usd(&usage(272_000, 0, 0, 0)), 1.36));
        // Above 272K: 2x input, 1.5x output — $10 / $45.
        assert!(close(cost.cost_usd(&usage(1_000_000, 0, 0, 0)), 10.0));
        assert!(close(
            cost.cost_usd(&usage(300_000, 0, 0, 1_000_000)),
            3.0 + 45.0
        ));
        // Cached input above 272K: $1.00 (UNVERIFIED — see `gpt_5_5` docs).
        assert!(close(cost.cost_usd(&usage(0, 1_000_000, 0, 0)), 1.0));
        // No separate cache-write charge: writes bill at the band's input
        // rate, $5 below 272K and $10 above.
        assert!(close(cost.cost_usd(&usage(0, 0, 100_000, 0)), 0.5));
        assert!(close(cost.cost_usd(&usage(0, 0, 1_000_000, 0)), 10.0));
    }

    #[test]
    fn test_opencode_zen_protocol_selection() {
        // GPT models → Responses API
        let gpt = ModelConfig::opencode_zen("gpt-5.5");
        assert_eq!(gpt.api, ApiProtocol::OpenAiResponses);
        assert_eq!(gpt.provider, "opencode-zen");
        assert_eq!(gpt.base_url, "https://opencode.ai/zen/v1");

        // Grok and Muse Spark models are also Responses-only on Zen
        for id in ["grok-4.7", "grok-build-0.1", "muse-spark-1.3"] {
            let config = ModelConfig::opencode_zen(id);
            assert_eq!(config.api, ApiProtocol::OpenAiResponses, "{id}");
            assert!(config.reasoning, "{id}");
            assert!(config.compat.is_none(), "{id}");
            assert!(config.anthropic.is_none(), "{id}");
        }

        // Claude and Qwen models → Anthropic Messages with Bearer auth
        for id in ["claude-sonnet-5", "qwen3.7-max"] {
            let config = ModelConfig::opencode_zen(id);
            assert_eq!(config.api, ApiProtocol::AnthropicMessages, "{id}");
            let compat = config.anthropic.expect("anthropic compat set");
            assert!(compat.bearer_auth);
        }

        // Everything else → Chat Completions
        for id in ["deepseek-v4-pro", "minimax-m3", "glm-5.2", "kimi-k2.7-code"] {
            let config = ModelConfig::opencode_zen(id);
            assert_eq!(config.api, ApiProtocol::OpenAiCompletions, "{id}");
            assert!(config.compat.is_some());
        }

        // Unsupported families fall through to Chat Completions (with a warning).
        for id in ["gemini-3.5-pro", "jev-1"] {
            let config = ModelConfig::opencode_zen(id);
            assert_eq!(config.api, ApiProtocol::OpenAiCompletions, "{id}");
        }
    }

    /// OpenCode Claude routes carry the same thinking mode and structured-output
    /// support as the matching direct-API presets: without native structured
    /// output, `prompt_structured` forces a tool, which Fable 5.1 and Opus 5.5
    /// reject with a 400.
    #[test]
    fn opencode_claude_compat_matches_presets() {
        for preset in [
            ModelConfig::claude_fable_5(),
            ModelConfig::claude_fable_5_1(),
            ModelConfig::claude_fable_5_2(),
            ModelConfig::claude_opus_5_5(),
            ModelConfig::claude_opus_5(),
            ModelConfig::claude_opus_4_8(),
            ModelConfig::claude_sonnet_5(),
            ModelConfig::claude_haiku_4_5(),
        ] {
            let want = preset.anthropic.unwrap();
            let got = ModelConfig::opencode_zen(preset.id.clone())
                .anthropic
                .unwrap();
            assert!(got.bearer_auth, "{}", preset.id);
            assert_eq!(
                got.adaptive_thinking, want.adaptive_thinking,
                "{}",
                preset.id
            );
            assert_eq!(
                got.native_structured_output, want.native_structured_output,
                "{}",
                preset.id
            );
        }

        // Non-Claude Anthropic-protocol families keep the defaults: adaptive,
        // tool-forced structured output.
        let qwen = ModelConfig::opencode_zen("qwen3.7-max").anthropic.unwrap();
        assert!(qwen.bearer_auth && qwen.adaptive_thinking && !qwen.native_structured_output);
        let minimax = ModelConfig::opencode_go("minimax-m3").anthropic.unwrap();
        assert!(minimax.bearer_auth && minimax.adaptive_thinking);
        assert!(!minimax.native_structured_output);
    }

    #[test]
    fn claude_id_compat_by_generation() {
        // (id, adaptive thinking, native structured output)
        for (id, adaptive, native) in [
            ("claude-3-5-sonnet-20241022", false, false),
            ("claude-3-7-sonnet", false, false),
            ("claude-sonnet-4", false, false),
            ("claude-sonnet-4-20250514", false, false),
            ("claude-opus-4-1", false, false),
            ("claude-opus-4-5", false, true),
            ("claude-sonnet-4.5", false, true),
            ("claude-haiku-4-5-20251001", false, true),
            ("claude-sonnet-4-6", true, true),
            ("claude-opus-4-8", true, true),
            ("claude-sonnet-5", true, true),
            ("claude-fable-5-1", true, true),
            ("claude-fable-5-2", true, true),
            ("Claude-Opus-5-5", true, true),
            ("claude-nextgen", true, true),
            // A suffix on the minor token: read its leading digits. These all
            // used to read as minor 0 (4.0: legacy, tool-forced).
            ("claude-opus-4-6[1m]", true, true),
            ("claude-sonnet-4-5@20250929", false, true),
            ("claude-opus-4-6-v1:0", true, true),
            ("claude-haiku-4-5-20251001-v1:0", false, true),
            // A suffix on the major ends the version: no minor follows.
            ("claude-sonnet-4@20250514", false, false),
            ("claude-opus-5[1m]", true, true),
            // ... so a digit token after it is not read as the minor: 4.0
            // (legacy, tool-forced), not 4.5.
            ("claude-sonnet-4[1m]-5", false, false),
            // Controls: an 8-digit date is still never a minor version.
            ("claude-opus-4@20250514", false, false),
            ("claude-sonnet-4-20250514-v1:0", false, false),
        ] {
            let c = AnthropicCompat::for_claude_id(id);
            assert_eq!(c.adaptive_thinking, adaptive, "{id}");
            assert_eq!(c.native_structured_output, native, "{id}");
            assert!(!c.bearer_auth, "{id}");
        }
    }

    /// A named Claude preset sets its compat by hand; it must carry the same
    /// effort flags, and send the same effort, as a config built from the
    /// bare id (before #498 the Sonnet 4.6 preset sent `xhigh`, which the
    /// model rejects).
    #[test]
    fn claude_presets_send_the_effort_their_id_implies() {
        let mut seen = 0;
        for preset in ModelConfig::presets() {
            if preset.provider != "anthropic" {
                continue;
            }
            seen += 1;
            let got = preset
                .anthropic
                .clone()
                .expect("a Claude preset has compat");
            let want = AnthropicCompat::for_claude_id(&preset.id);
            assert_eq!(
                (got.supports_xhigh_effort, got.supports_max_effort),
                (want.supports_xhigh_effort, want.supports_max_effort),
                "{}",
                preset.id
            );
            for level in [
                ThinkingLevel::Off,
                ThinkingLevel::Minimal,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max,
            ] {
                assert_eq!(
                    got.effort(level),
                    want.effort(level),
                    "{} {level:?}",
                    preset.id
                );
            }
        }
        assert!(seen >= 10, "only {seen} Claude presets found");
    }

    /// #498: `xhigh` arrived with 4.7 and `max` with 4.6, so the ladder is
    /// not a ceiling — 4.6 takes `max` without `xhigh`. A level the model
    /// lacks goes down, never up.
    #[test]
    fn claude_id_effort_levels_by_generation() {
        use ThinkingLevel::{High, Low, Max, Medium, Minimal, Off, XHigh};
        // (id, what XHigh is sent as, what Max is sent as)
        for (id, xhigh, max) in [
            ("claude-opus-4-6", "high", "max"),
            ("claude-sonnet-4-6", "high", "max"),
            ("claude-opus-4-6[1m]", "high", "max"),
            ("claude-opus-4-6-v1:0", "high", "max"),
            ("claude-mythos-preview", "high", "max"),
            // A suffix must not be read as the model's version.
            ("claude-mythos-preview-20260407", "high", "max"),
            ("Claude-Mythos-Preview@20260407", "high", "max"),
            ("claude-opus-4-7", "xhigh", "max"),
            ("claude-opus-4-8", "xhigh", "max"),
            ("claude-sonnet-5", "xhigh", "max"),
            ("claude-haiku-5-5", "xhigh", "max"),
            ("claude-fable-5-2", "xhigh", "max"),
            ("claude-mythos-5-2", "xhigh", "max"),
            // No version: current generation.
            ("claude-nextgen", "xhigh", "max"),
        ] {
            let c = AnthropicCompat::for_claude_id(id);
            assert_eq!(c.effort(XHigh), Some(xhigh), "{id}");
            assert_eq!(c.effort(Max), Some(max), "{id}");
            // The lower levels are the same on every model.
            assert_eq!(c.effort(Off), None, "{id}");
            assert_eq!(c.effort(Minimal), Some("low"), "{id}");
            assert_eq!(c.effort(Low), Some("low"), "{id}");
            assert_eq!(c.effort(Medium), Some("medium"), "{id}");
            assert_eq!(c.effort(High), Some("high"), "{id}");
        }
        // Before 4.6: budget thinking, so no effort is sent at all — and the
        // flags are off, should a caller turn adaptive thinking on.
        let old = AnthropicCompat::for_claude_id("claude-opus-4-5");
        assert_eq!(old.effort(Max), None);
        assert!(!old.supports_xhigh_effort && !old.supports_max_effort);

        // OpenCode's Anthropic-protocol route infers the same flags.
        let zen = ModelConfig::opencode_zen("claude-opus-4-6")
            .anthropic
            .unwrap();
        assert_eq!(zen.effort(XHigh), Some("high"));
        assert_eq!(zen.effort(Max), Some("max"));

        // The clamps are ones the one-time warning knows (the warning itself
        // is asserted in tests/effort_clamp_log_test.rs).
        assert!(effort_clamp_slot(XHigh, "high").is_some());
        assert!(effort_clamp_slot(Max, "xhigh").is_some());
        assert!(effort_clamp_slot(Max, "high").is_some());

        // A dated Mythos Preview id keeps the rest of what its family gets:
        // its date is not a version (it read as one, far above 4.7).
        let dated = AnthropicCompat::for_claude_id("claude-mythos-preview-20260407");
        assert!(dated.adaptive_thinking && dated.native_structured_output);
        assert_eq!(claude_version("claude-mythos-preview-20260407"), None);
        assert_eq!(claude_version("claude-nextgen-20270101"), None);
        assert_eq!(
            ModelConfig::takes_sampling_params("claude-mythos-preview-20260407"),
            ModelConfig::takes_sampling_params("claude-mythos-preview"),
        );

        // The documented limit: a versioned id behind a vendor prefix is not
        // read, so it keeps every level. Strip the prefix first.
        let prefixed = AnthropicCompat::for_claude_id("anthropic/claude-opus-4-6");
        assert_eq!(prefixed.effort(XHigh), Some("xhigh"));

        // The flags survive storage: a stored Sonnet 4.6 config still clamps.
        let json = serde_json::to_string(&ModelConfig::claude_sonnet_4_6()).unwrap();
        let back: ModelConfig = serde_json::from_str(&json).unwrap();
        let back = back.anthropic.expect("compat is stored");
        assert_eq!(back.effort(XHigh), Some("high"));
        assert_eq!(back.effort(Max), Some("max"));

        // Every combination of the two flags, set by hand.
        let with = |x, m| {
            AnthropicCompat::default()
                .with_xhigh_effort(x)
                .with_max_effort(m)
        };
        assert_eq!(with(false, false).effort(XHigh), Some("high"));
        assert_eq!(with(false, false).effort(Max), Some("high"));
        assert_eq!(with(true, false).effort(XHigh), Some("xhigh"));
        assert_eq!(with(true, false).effort(Max), Some("xhigh"));
        // A config with no compat, or stored before the flags: as before.
        assert_eq!(AnthropicCompat::default().effort(XHigh), Some("xhigh"));
        assert_eq!(AnthropicCompat::default().effort(Max), Some("max"));
        let stored: AnthropicCompat =
            serde_json::from_str(r#"{"adaptive_thinking":true,"bearer_auth":false}"#).unwrap();
        assert!(stored.supports_xhigh_effort && stored.supports_max_effort);
    }

    /// Google: "This field is no longer supported and is silently ignored on
    /// Gemini 3.6 Flash and newer models" (temperature, topP, topK), and its
    /// Gemini 3.6 notes name Gemini 3.5 Flash-Lite too (#457).
    #[test]
    fn gemini_from_3_6_takes_no_sampling_params() {
        for (id, takes) in [
            ("gemini-3.6-flash", false),
            ("gemini-3.7-flash", false),
            ("gemini-3.8-flash", false),
            ("gemini-3.10-flash", false),
            ("gemini-3.5-flash-lite", false),
            ("gemini-4-argon", false),
            ("gemini-4-carbon", false),
            ("gemini-4.1-neon", false),
            ("Gemini-3.6-Flash", false),
            ("google/gemini-3.6-flash", false),
            ("models/gemini-3.8-flash", false),
            // Earlier models: honoured (Google only advises the defaults).
            ("gemini-3.5-flash", true),
            ("gemini-3.1-pro-preview", true),
            ("gemini-3.1-flash-lite", true),
            ("gemini-3-flash-preview", true),
            ("gemini-2.5-flash-lite", true),
            ("gemini-2.0-flash", true),
            // No version where one is expected.
            ("gemini-flash-latest", true),
            ("gemini-embedding-2", true),
            ("gemini-nano-banana-2.1", true),
            ("gemini-", true),
            ("gemini", true),
            ("gemini-x.6-flash", true),
            ("gemini-3.x-flash", true),
        ] {
            assert_eq!(takes_sampling_params(id), takes, "{id}");
            assert_eq!(
                ModelConfig::google(id, id).accepts_sampling_params,
                takes,
                "{id}"
            );
        }
        for (config, takes) in [
            (ModelConfig::gemini_4_argon(), false),
            (ModelConfig::gemini_4_carbon(), false),
            (ModelConfig::gemini_4_neon(), false),
            (ModelConfig::gemini_4_hydrogen(), false),
            (ModelConfig::gemini_3_8_flash(), false),
            (ModelConfig::gemini_3_6_flash(), false),
            (ModelConfig::gemini_3_5_flash_lite(), false),
            (ModelConfig::gemini_3_1_flash_lite(), true),
            (ModelConfig::gemini_3_flash_preview(), true),
            (ModelConfig::gemini_3_1_pro_preview(), true),
            (ModelConfig::gemini_2_5_flash_lite(), true),
            (
                ModelConfig::preset("openrouter", "google/gemini-3.6-flash").unwrap(),
                false,
            ),
            (ModelConfig::opencode_zen("gemini-3.8-flash"), false),
        ] {
            assert_eq!(config.accepts_sampling_params, takes, "{}", config.id);
        }
        // The caller's own flag still wins.
        assert!(
            ModelConfig::gemini_3_6_flash()
                .with_accepts_sampling_params(true)
                .accepts_sampling_params
        );
    }

    /// Every named Claude preset's limits are data too (#460): `limits.json`
    /// states the model's context window and most output, and the preset's
    /// own limits are what `config_limits` derives from them.
    #[test]
    fn every_claude_preset_has_its_limits_in_limits_json() {
        let mut seen = 0;
        for config in ModelConfig::presets().filter(|c| c.provider == "anthropic") {
            let (context_window, max_output) = crate::provider::limits::bundled()
                .get("anthropic", &config.id)
                .unwrap_or_else(|| panic!("{} has no limits in limits.json", config.id));
            assert_eq!(
                (config.context_window, config.max_tokens),
                config_limits((context_window, max_output), 16_000),
                "{}",
                config.id
            );
            // The generic constructor now builds the same limits.
            let generic = ModelConfig::anthropic(config.id.clone(), "x");
            assert_eq!(
                (generic.context_window, generic.max_tokens),
                (config.context_window, config.max_tokens),
                "{}",
                config.id
            );
            seen += 1;
        }
        assert_eq!(seen, 11);
        // The public reader states the model's own most output, not the
        // config's `max_tokens`.
        let most = |id| {
            crate::provider::ModelLimits::of("anthropic", id)
                .unwrap()
                .max_output
        };
        assert_eq!(most("claude-fable-5-2"), 128_000);
        assert_eq!(most("claude-haiku-4-5"), 64_000);
    }

    #[test]
    fn claude_from_4_7_takes_no_sampling_params() {
        for (id, takes) in [
            ("claude-opus-4-7", false),
            ("claude-opus-4-8", false),
            ("claude-opus-5-5", false),
            ("claude-sonnet-5", false),
            ("claude-haiku-5-5", false),
            ("claude-fable-5-1", false),
            ("claude-fable-5-2", false),
            ("claude-opus-4.7", false),
            ("claude-opus-4-7[1m]", false),
            // Before 4.7 they are still accepted (yoyo-evolve#1146 measured
            // Haiku 4.5).
            ("claude-opus-4-6", true),
            ("claude-sonnet-4-6", true),
            ("claude-haiku-4-5-20251001", true),
            ("claude-3-5-sonnet-20241022", true),
            // A date is not a minor version: 4.0.
            ("claude-sonnet-4-20250514", true),
            // No Claude version.
            ("MiniMax-M2", true),
            // The Claude name is read wherever it starts (#476): after a
            // `vendor/` prefix, or Bedrock's `anthropic.`.
            ("anthropic.claude-opus-4-7", false),
            ("anthropic/claude-opus-5.5", false),
            ("us.anthropic.claude-opus-5-5-v1:0", false),
            ("anthropic/claude-sonnet-4.6", true),
            ("us.anthropic.claude-opus-4-6-v1:0", true),
            ("anthropic.claude-3-5-sonnet-20241022-v2:0", true),
            ("anthropic.claude-v2:1", true),
            ("anthropic/claude-sonnet-4.5:beta", true),
            ("vertex_ai/claude-opus-5-5@20260101", false),
            ("anthropic/claude-opus-4.7:thinking", false),
            ("publishers/anthropic/models/claude-opus-4-7", false),
            // A `/` after the name does not hide it.
            ("claude-opus-5-5/thinking", false),
            // A name that only contains `claude-` is read the same way: no
            // version, no change; a number from 5 on reads as a version.
            ("my-claude-router", true),
            ("team-claude-3-5-sonnet", true),
            ("my-claude-proxy-8", false),
            // GPT-6: no model defaults to effort `none`, which a temperature
            // needs, and this crate never sends `none`.
            ("gpt-6-luna", false),
            ("gpt-6.1-sol", false),
            ("GPT-6-Astra", false),
            ("openai/gpt-6-sol", false),
            // Other OpenAI models keep it (not established for the 5.x
            // reasoning models).
            ("gpt-5.5", true),
            ("gpt-4.1", true),
            ("o4-mini", true),
        ] {
            assert_eq!(takes_sampling_params(id), takes, "{id}");
            for config in [
                ModelConfig::anthropic(id, id),
                ModelConfig::opencode_zen(id),
                ModelConfig::openai(id, id),
                ModelConfig::openai_responses(id, id),
            ] {
                assert_eq!(config.accepts_sampling_params, takes, "{id}");
            }
        }
        // GPT-6 on OpenRouter inherits it from the vendor preset.
        assert!(
            !ModelConfig::preset("openrouter", "openai/gpt-6-luna")
                .unwrap()
                .accepts_sampling_params
        );
        // Presets inherit it, on Bedrock and OpenRouter too; other providers
        // keep sending a temperature.
        for config in [
            ModelConfig::claude_opus_5_5(),
            ModelConfig::claude_haiku_5_5(),
            ModelConfig::preset("bedrock", "us.anthropic.claude-sonnet-5").unwrap(),
            ModelConfig::preset("openrouter", "anthropic/claude-sonnet-5").unwrap(),
        ] {
            assert!(!config.accepts_sampling_params, "{}", config.id);
        }
        for config in [
            ModelConfig::claude_haiku_4_5(),
            ModelConfig::claude_sonnet_4_6(),
            ModelConfig::preset("bedrock", "anthropic.claude-haiku-4-5-20251001-v1:0").unwrap(),
            ModelConfig::openai("gpt-4o", "GPT-4o"),
            ModelConfig::google("gemini-3.1-pro-preview", "Gemini"),
            ModelConfig::mock(),
        ] {
            assert!(config.accepts_sampling_params, "{}", config.id);
        }
        assert!(
            !ModelConfig::mock()
                .with_accepts_sampling_params(false)
                .accepts_sampling_params
        );
        // Every preset agrees with its id (a preset written as a literal
        // instead of `..Self::anthropic(..)` would otherwise send a
        // temperature to a model that rejects it).
        for config in ModelConfig::presets() {
            let expected = match config.provider.as_str() {
                "anthropic" | "openai" | "google" => takes_sampling_params(&config.id),
                _ => true,
            };
            assert_eq!(config.accepts_sampling_params, expected, "{}", config.id);
        }
        for (bedrock_id, _) in BEDROCK_CLAUDE_IDS {
            let id = format!("anthropic.{bedrock_id}");
            let config = ModelConfig::preset("bedrock", &id).unwrap();
            let anthropic_id = ModelConfig::bedrock_anthropic_id(&id).unwrap();
            assert_eq!(
                config.accepts_sampling_params,
                takes_sampling_params(&anthropic_id),
                "{id}"
            );
        }
        // Known limit: a config persisted before the field existed loads with
        // it on (serde cannot see the id); the docs say to rebuild it.
        let mut json = serde_json::to_value(ModelConfig::claude_opus_5_5()).unwrap();
        json.as_object_mut()
            .unwrap()
            .remove("accepts_sampling_params");
        let back: ModelConfig = serde_json::from_value(json).unwrap();
        assert!(back.accepts_sampling_params);
    }

    #[test]
    fn test_opencode_go_protocol_selection() {
        // GPT, Grok and Muse Spark models → Responses API
        for id in [
            "gpt-6-luna",
            "gpt-5.6-luna",
            "grok-4.7",
            "grok-4.6",
            "muse-spark-1.3-contributor",
        ] {
            let config = ModelConfig::opencode_go(id);
            assert_eq!(config.api, ApiProtocol::OpenAiResponses, "{id}");
            assert_eq!(config.base_url, "https://opencode.ai/zen/go/v1");
            assert!(config.compat.is_none(), "{id}");
        }

        // Qwen and MiniMax models → Anthropic Messages with Bearer auth
        for id in ["qwen3.7-max", "minimax-m3"] {
            let config = ModelConfig::opencode_go(id);
            assert_eq!(config.api, ApiProtocol::AnthropicMessages, "{id}");
            assert_eq!(config.base_url, "https://opencode.ai/zen/go/v1");
            assert!(config.anthropic.expect("anthropic compat set").bearer_auth);
        }

        // Everything else → Chat Completions
        for id in [
            "glm-5.2",
            "kimi-k2.7-code",
            "deepseek-v4-flash",
            "mimo-v2.5",
        ] {
            let config = ModelConfig::opencode_go(id);
            assert_eq!(config.api, ApiProtocol::OpenAiCompletions, "{id}");
            assert_eq!(config.provider, "opencode-go", "{id}");
        }
    }

    #[test]
    fn test_model_config_openai() {
        let config = ModelConfig::openai("gpt-4o", "GPT-4o");
        assert_eq!(config.api, ApiProtocol::OpenAiCompletions);
        let compat = config.compat.unwrap();
        assert!(compat.supports_store);
        assert!(compat.supports_developer_role);
        assert_eq!(compat.max_tokens_field, MaxTokensField::MaxCompletionTokens);
    }

    #[test]
    fn test_openai_compat_variants() {
        let xai = OpenAiCompat::xai();
        assert_eq!(xai.thinking_format, ThinkingFormat::Xai);
        assert!(!xai.supports_store);

        let groq = OpenAiCompat::groq();
        assert!(groq.supports_usage_in_streaming);
        assert!(!groq.supports_store);

        // OpenRouter takes `max_completion_tokens`, unlike the default.
        let openrouter = OpenAiCompat::openrouter();
        assert_eq!(
            openrouter.max_tokens_field,
            MaxTokensField::MaxCompletionTokens
        );
        assert!(openrouter.supports_usage_in_streaming);

        let deepseek = OpenAiCompat::deepseek();
        assert_eq!(deepseek.max_tokens_field, MaxTokensField::MaxTokens);
        assert!(deepseek.supports_reasoning_effort);
        assert!(deepseek.supports_thinking_control);

        let zai = OpenAiCompat::zai();
        assert!(zai.supports_usage_in_streaming);
        assert!(!zai.supports_store);

        let minimax = OpenAiCompat::minimax();
        assert!(minimax.supports_usage_in_streaming);
        assert!(!minimax.supports_store);

        let ollama = OpenAiCompat::ollama();
        assert!(ollama.requires_assistant_after_tool_result);
        assert!(!ollama.requires_tool_result_name);

        let qwen = OpenAiCompat::qwen();
        assert_eq!(qwen.thinking_format, ThinkingFormat::Qwen);
        assert_eq!(qwen.max_tokens_field, MaxTokensField::MaxTokens);
        assert!(qwen.supports_usage_in_streaming);
        assert!(!qwen.supports_reasoning_effort);
        assert!(!qwen.supports_thinking_control);
    }

    #[test]
    fn test_model_config_deserializes_without_anthropic_field() {
        // Configs persisted before 0.9.0 have no `anthropic` field.
        let mut value = serde_json::to_value(ModelConfig::anthropic("m", "M")).unwrap();
        value.as_object_mut().unwrap().remove("anthropic");
        let config: ModelConfig = serde_json::from_value(value).unwrap();
        assert!(config.anthropic.is_none());
    }

    #[test]
    fn test_anthropic_compat_deserializes_from_partial_json() {
        // Container-level serde(default): missing fields use Default (adaptive on).
        let compat: AnthropicCompat = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(compat.adaptive_thinking);
        assert!(!compat.bearer_auth);

        let compat: AnthropicCompat =
            serde_json::from_value(serde_json::json!({"bearer_auth": true})).unwrap();
        assert!(compat.adaptive_thinking);
        assert!(compat.bearer_auth);
        // Configs persisted before the flag existed load with it off, so
        // they keep tool-forcing exactly as before.
        assert!(!compat.native_structured_output);
        assert!(!AnthropicCompat::default().native_structured_output);
        assert!(!AnthropicCompat::legacy().native_structured_output);
    }

    /// Every Claude preset names a model that the structured-outputs page
    /// lists as supporting `output_config.format`, so each opts into it. A
    /// bare `ModelConfig::anthropic(..)` infers it from the id (see
    /// `test_model_config_anthropic`).
    #[test]
    fn claude_presets_use_native_structured_output() {
        for mc in [
            ModelConfig::claude_fable_5(),
            ModelConfig::claude_fable_5_1(),
            ModelConfig::claude_fable_5_2(),
            ModelConfig::claude_opus_5_5(),
            ModelConfig::claude_opus_5(),
            ModelConfig::claude_opus_4_8(),
            ModelConfig::claude_sonnet_5(),
            ModelConfig::claude_sonnet_5_5(),
            ModelConfig::claude_sonnet_4_6(),
            ModelConfig::claude_haiku_5_5(),
            ModelConfig::claude_haiku_4_5(),
        ] {
            let compat = mc.anthropic.as_ref().expect("preset sets compat");
            assert!(compat.native_structured_output, "{}", mc.id);
            // Adaptive thinking from 4.6 on; Haiku 4.5 accepts only budget
            // thinking and 400s on `type: "adaptive"`.
            assert_eq!(
                compat.adaptive_thinking,
                mc.id != "claude-haiku-4-5",
                "{}",
                mc.id
            );
            assert!(!compat.bearer_auth, "{}", mc.id);
        }
        // A Claude id with no recognisable version is current generation.
        let unknown = ModelConfig::anthropic("claude-x", "X").anthropic.unwrap();
        assert!(unknown.adaptive_thinking && unknown.native_structured_output);
        // A non-Claude id (behind a Messages-protocol gateway) keeps the
        // provider defaults: no native structured outputs a gateway may reject.
        assert!(ModelConfig::anthropic("glm-4.7", "GLM").anthropic.is_none());
    }

    #[test]
    fn test_openai_compat_deserializes_without_assistant_after_tool_result_flag() {
        let compat: OpenAiCompat = serde_json::from_value(serde_json::json!({
            "supports_store": false,
            "supports_developer_role": false,
            "supports_reasoning_effort": false,
            "supports_thinking_control": false,
            "supports_usage_in_streaming": true,
            "max_tokens_field": "max_tokens",
            "requires_tool_result_name": false,
            "thinking_format": "open_ai"
        }))
        .unwrap();

        assert!(!compat.requires_assistant_after_tool_result);
    }

    #[test]
    fn test_model_config_local_remains_neutral() {
        let config = ModelConfig::local("http://localhost:1234/v1", "local-model");
        assert_eq!(config.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(config.provider, "local");
        assert_eq!(config.base_url, "http://localhost:1234/v1");
        let compat = config.compat.unwrap();
        assert!(!compat.requires_assistant_after_tool_result);
    }

    #[test]
    fn test_model_config_ollama() {
        let config = ModelConfig::ollama("http://localhost:11434/v1", "llama3.1:8b");
        assert_eq!(config.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(config.provider, "ollama");
        assert_eq!(config.id, "llama3.1:8b");
        assert_eq!(config.name, "llama3.1:8b");
        assert_eq!(config.base_url, "http://localhost:11434/v1");
        let compat = config.compat.unwrap();
        assert!(compat.requires_assistant_after_tool_result);
    }

    #[test]
    fn test_model_config_openai_compat() {
        let config = ModelConfig::openai_compat(
            "http://localhost:1234/v1",
            "qwen3-local",
            "qwen",
            OpenAiCompat::qwen(),
        );
        assert_eq!(config.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(config.provider, "qwen");
        assert_eq!(config.id, "qwen3-local");
        assert_eq!(config.name, "qwen3-local");
        assert_eq!(config.base_url, "http://localhost:1234/v1");
        let compat = config.compat.unwrap();
        assert_eq!(compat.thinking_format, ThinkingFormat::Qwen);
    }

    #[test]
    fn test_model_config_qwen() {
        let config = ModelConfig::qwen("qwen3.6-plus", "Qwen 3.6 Plus");
        assert_eq!(config.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(config.provider, "qwen");
        assert_eq!(
            config.base_url,
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
        );
        assert!(config.reasoning);
        let compat = config.compat.unwrap();
        assert_eq!(compat.thinking_format, ThinkingFormat::Qwen);
        assert_eq!(compat.max_tokens_field, MaxTokensField::MaxTokens);
    }

    #[test]
    fn test_model_config_zai() {
        let config = ModelConfig::zai("glm-4.7", "GLM 4.7");
        assert_eq!(config.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(config.provider, "zai");
        assert_eq!(config.base_url, "https://api.z.ai/api/paas/v4");
        assert!(config.compat.is_some());
    }

    #[test]
    fn test_model_config_minimax() {
        let config = ModelConfig::minimax("MiniMax-M3", "MiniMax M3");
        assert_eq!(config.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(config.provider, "minimax");
        assert_eq!(config.base_url, "https://api.minimax.io/v1");
        assert_eq!(config.context_window, 1_000_000);
        assert!(config.compat.is_some());
    }

    #[test]
    fn test_model_config_deepseek() {
        let config = ModelConfig::deepseek("deepseek-v4-flash", "DeepSeek V4 Flash");
        assert_eq!(config.api, ApiProtocol::OpenAiCompletions);
        assert_eq!(config.provider, "deepseek");
        assert_eq!(config.base_url, "https://api.deepseek.com");
        assert_eq!(config.context_window, 1_000_000);
        assert_eq!(config.max_tokens, 384_000);
        assert!(config.reasoning);
        assert!(config.compat.is_some());
    }

    #[test]
    fn test_api_protocol_display() {
        assert_eq!(
            ApiProtocol::AnthropicMessages.to_string(),
            "anthropic_messages"
        );
        assert_eq!(
            ApiProtocol::OpenAiCompletions.to_string(),
            "openai_completions"
        );
        assert_eq!(
            ApiProtocol::GoogleGenerativeAi.to_string(),
            "google_generative_ai"
        );
    }

    #[test]
    fn test_cost_config_default() {
        let cost = CostConfig::default();
        assert_eq!(cost.input_per_million, 0.0);
        assert_eq!(cost.output_per_million, 0.0);
    }

    /// A constructor with no listed price must say so with `None` rather than
    /// all-zero rates that read as free (#172): generic constructors given an
    /// id no installed table lists (other tests install the fixture), and gateways/custom endpoints for any
    /// id — their billing is not the vendor's list price, so they never look
    /// the table up, even for an id it lists.
    #[test]
    fn unknown_ids_and_gateways_are_unpriced() {
        let unpriced = [
            ModelConfig::custom(ApiProtocol::BedrockConverseStream, "p", "u", "m", "M"),
            // A custom config named like a first-party provider is still custom.
            ModelConfig::custom(
                ApiProtocol::AnthropicMessages,
                "anthropic",
                "u",
                "claude-sonnet-5",
                "S",
            ),
            ModelConfig::mock(),
            ModelConfig::anthropic("claude-x", "X"),
            ModelConfig::openai("gpt-x", "X"),
            ModelConfig::openai_responses("gpt-x", "X"),
            ModelConfig::local("http://localhost:1234/v1", "m"),
            ModelConfig::local("http://localhost:1234/v1", "gpt-5.5"),
            ModelConfig::opencode_zen("claude-sonnet-5"),
            ModelConfig::opencode_zen("gpt-5.5"),
            ModelConfig::opencode_go("glm-5.2"),
            ModelConfig::openai_compat("http://h/v1", "m", "p", OpenAiCompat::default()),
            ModelConfig::openai_compat("http://h/v1", "gpt-5.5", "openai", OpenAiCompat::openai()),
            ModelConfig::ollama("http://localhost:11434/v1", "m"),
            ModelConfig::zai("glm-5", "GLM-5"),
            ModelConfig::minimax("MiniMax-M1", "M1"),
            ModelConfig::qwen("qwen-plus", "Qwen"),
            ModelConfig::xai("grok-4-1-fast", "Grok"),
            ModelConfig::groq("llama-3.3-70b-versatile", "Llama"),
            // A DeepSeek id the fixture does not list (the retired names are).
            ModelConfig::deepseek("deepseek-chat", "DeepSeek"),
            ModelConfig::mistral("mistral-large-latest", "Mistral"),
            ModelConfig::google("gemini-3-pro", "Gemini"),
            // `meta` looks its id up too: the contributor tier is not listed,
            // so it is unknown rather than billed at the standard rate.
            ModelConfig::meta("muse-spark-1.2-contributor", "Contributor"),
        ];
        for mc in unpriced {
            assert!(
                mc.cost.is_none(),
                "{} ({}) should be unpriced",
                mc.id,
                mc.provider
            );
        }
    }

    /// `PRICED_PROVIDERS` is exactly the set of providers whose constructors
    /// look prices up (the override warning relies on it). `priced()` also
    /// debug-asserts membership, so a new pricing constructor cannot miss it.
    #[test]
    fn default_limits_are_told_from_looked_up_ones() {
        // A first-party id with no preset, at the constructor's defaults.
        assert!(ModelConfig::openai("my-finetune", "x").has_default_limits());
        assert!(ModelConfig::openai_responses("o9-mini", "x").has_default_limits());
        assert!(ModelConfig::generic("xai", "grok-unknown")
            .unwrap()
            .has_default_limits());
        // A preset id built generically still has guessed limits.
        assert!(ModelConfig::openai("gpt-5.5", "x").has_default_limits());
        // Every preset has looked-up limits.
        for preset in ModelConfig::presets() {
            assert!(!preset.has_default_limits(), "{}", preset.id);
        }
        // Limits set by the caller are not guesses.
        let mut set = ModelConfig::openai("my-finetune", "x");
        set.context_window = 32_768;
        assert!(!set.has_default_limits());
        assert!(ModelConfig::anthropic("claude-unknown", "x").has_default_limits());
        // Gateways, local servers and test configs are never judged, even
        // under a first-party provider string.
        assert!(!ModelConfig::anthropic("glm-5.3", "x").has_default_limits());
        let compat = ModelConfig::openai_compat(
            "https://gateway.test/v1",
            "my-finetune",
            "openai",
            OpenAiCompat::default(),
        );
        assert_eq!((compat.context_window, compat.max_tokens), (128_000, 4096));
        assert!(!compat.has_default_limits());
        let custom = ModelConfig::custom(
            ApiProtocol::OpenAiCompletions,
            "openai",
            "https://gateway.test/v1",
            "my-finetune",
            "x",
        );
        assert!(!custom.has_default_limits());
        let mut moved = ModelConfig::openai("my-finetune", "x");
        moved.base_url = "https://gateway.test/v1".into();
        assert!(!moved.has_default_limits());
        assert!(!ModelConfig::local("http://localhost:1234/v1", "m").has_default_limits());
        assert!(!ModelConfig::opencode_zen("m").has_default_limits());
        assert!(!ModelConfig::mock().has_default_limits());
    }

    #[test]
    fn priced_providers_match_the_constructors() {
        use crate::provider::PRICED_PROVIDERS;
        let looked_up = [
            ModelConfig::anthropic("m", "M"),
            ModelConfig::openai("m", "M"),
            ModelConfig::openai_responses("m", "M"),
            ModelConfig::google("m", "M"),
            ModelConfig::xai("m", "M"),
            ModelConfig::groq("m", "M"),
            ModelConfig::deepseek("m", "M"),
            ModelConfig::mistral("m", "M"),
            ModelConfig::zai("m", "M"),
            ModelConfig::minimax("m", "M"),
            ModelConfig::qwen("m", "M"),
            ModelConfig::meta("m", "M"),
        ];
        let mut providers: Vec<&str> = looked_up.iter().map(|c| c.provider.as_str()).collect();
        providers.sort();
        providers.dedup();
        let mut expected = PRICED_PROVIDERS.to_vec();
        expected.sort();
        assert_eq!(providers, expected);
        assert!(looked_up.iter().all(|c| c.list_priced));
        for gateway in [
            ModelConfig::opencode_zen("m"),
            ModelConfig::opencode_go("m"),
            ModelConfig::local("http://h", "m"),
            ModelConfig::ollama("http://h", "m"),
            ModelConfig::mock(),
        ] {
            assert!(!PRICED_PROVIDERS.contains(&gateway.provider.as_str()));
            assert!(!gateway.list_priced);
        }
    }

    /// The generic first-party constructors price an id the table lists —
    /// with exactly the named preset's rates.
    #[test]
    fn generic_constructors_price_listed_ids() {
        crate::provider::prices::enable_test_prices();
        let pairs = [
            (
                ModelConfig::anthropic("claude-sonnet-5", "S"),
                ModelConfig::claude_sonnet_5(),
            ),
            (
                ModelConfig::anthropic("claude-opus-5-5", "O"),
                ModelConfig::claude_opus_5_5(),
            ),
            (ModelConfig::openai("gpt-5.5", "G"), ModelConfig::gpt_5_5()),
            (
                ModelConfig::openai_responses("gpt-5.5", "G"),
                ModelConfig::gpt_5_5(),
            ),
            (
                ModelConfig::openai("gpt-6-sol", "G"),
                ModelConfig::gpt_6_sol(),
            ),
        ];
        for (generic, preset) in pairs {
            assert!(generic.cost.is_some(), "{} unpriced", generic.id);
            assert_eq!(generic.cost, preset.cost, "{}", generic.id);
        }
    }

    /// `with_prices` replaces a listed model's cost and leaves the rest.
    #[test]
    fn with_prices_replaces_only_listed_models() {
        let table = crate::provider::PriceTable::from_json_str(
            r#"{"schema": 1, "providers": {
                "anthropic": {"claude-sonnet-5": {"input": 1.8, "output": 9.0}},
                "local": {"qwen3": {"input": 0, "output": 0}}}}"#,
        )
        .unwrap();
        let sonnet = ModelConfig::claude_sonnet_5().with_prices(&table);
        assert_eq!(sonnet.cost, Some(CostConfig::new(1.8, 9.0)));
        let opus = ModelConfig::claude_opus_5().with_prices(&table);
        assert_eq!(opus.cost, ModelConfig::claude_opus_5().cost);
        let unknown = ModelConfig::mistral("mistral-large-latest", "M").with_prices(&table);
        assert!(unknown.cost.is_none());
        // Explicit, so it applies to a local endpoint too: free, not unknown.
        let local = ModelConfig::local("http://localhost:1234/v1", "qwen3").with_prices(&table);
        assert_eq!(local.cost, Some(CostConfig::new(0.0, 0.0)));
    }

    /// `with_limits_from` applies a listed model's limits to any config, by
    /// the constructors' rule, and leaves the rest (#483).
    #[test]
    fn with_limits_from_applies_only_stated_limits() {
        let table = crate::provider::PriceTable::from_json_str(
            r#"{"schema": 1, "providers": {
                "gw": {
                    "big": {"input": 1, "output": 4, "context_window": 1000000, "max_output": 200000},
                    "mid": {"input": 1, "output": 4, "context_window": 200000, "max_output": 40000},
                    "small": {"input": 1, "output": 4, "context_window": 32000, "max_output": 6000},
                    "bare": {"input": 1, "output": 4}}}}"#,
        )
        .unwrap();
        let gateway = |id: &str| {
            ModelConfig::openai_compat("https://gw.example/v1", id, "gw", OpenAiCompat::default())
        };
        let defaults = gateway("x");
        let limits = |c: &ModelConfig| (c.context_window, c.max_tokens);

        // Half the most output, capped at 64,000.
        let big = gateway("big").with_limits_from(&table);
        assert_eq!(limits(&big), (1_000_000, 64_000));
        // Half (20,000) when that is above the config's own figure.
        assert!(defaults.max_tokens < 20_000);
        assert_eq!(
            limits(&gateway("mid").with_limits_from(&table)),
            (200_000, 20_000)
        );
        // Never below the config's own figure, nor above the model's most.
        assert!(defaults.max_tokens > 3_000);
        assert_eq!(
            limits(&gateway("small").with_limits_from(&table)),
            (32_000, defaults.max_tokens)
        );
        let mut asks_more = gateway("small");
        asks_more.max_tokens = 16_000;
        assert_eq!(limits(&asks_more.with_limits_from(&table)), (32_000, 6_000));
        // A max_tokens the caller raised first is kept when the model allows it.
        let mut raised = gateway("big");
        raised.max_tokens = 150_000;
        assert_eq!(
            limits(&raised.with_limits_from(&table)),
            (1_000_000, 150_000)
        );
        // Twice is the same as once, and the cost is not touched: none
        // stays none, and one already set is not replaced by the entry's.
        let twice = big.clone().with_limits_from(&table);
        assert_eq!(limits(&twice), limits(&big));
        assert!(big.cost.is_none());
        let mut costed = gateway("big");
        costed.cost = Some(CostConfig::new(9.0, 9.0));
        assert_eq!(
            costed.with_limits_from(&table).cost,
            Some(CostConfig::new(9.0, 9.0))
        );
        // The usual pair, in either order: rates and limits both land.
        for both in [
            gateway("big").with_prices(&table).with_limits_from(&table),
            gateway("big").with_limits_from(&table).with_prices(&table),
        ] {
            assert_eq!(both.cost, Some(CostConfig::new(1.0, 4.0)));
            assert_eq!(limits(&both), (1_000_000, 64_000));
        }
        // A preset that already asks the capped figure keeps it.
        let sonnet = ModelConfig::claude_sonnet_5();
        let anthropic = crate::provider::PriceTable::from_json_str(
            r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5":
                {"input": 1, "output": 4, "context_window": 500000, "max_output": 128000}}}}"#,
        )
        .unwrap();
        let listed = sonnet.clone().with_limits_from(&anthropic);
        assert_eq!(limits(&listed), (500_000, sonnet.max_tokens));
        // No limits in the entry, no entry, another provider: unchanged.
        assert_eq!(
            limits(&gateway("bare").with_limits_from(&table)),
            limits(&defaults)
        );
        assert_eq!(
            limits(&gateway("x").with_limits_from(&table)),
            limits(&defaults)
        );
        let other = ModelConfig::openai_compat(
            "https://o.example/v1",
            "big",
            "other",
            OpenAiCompat::default(),
        );
        assert_eq!(limits(&other.with_limits_from(&table)), limits(&defaults));
        // Only the table passed is read: a model this crate has bundled
        // limits for stays as it is when that table does not state them.
        assert!(crate::provider::ModelLimits::of("anthropic", "claude-sonnet-5").is_some());
        let proxied = || {
            ModelConfig::openai_compat(
                "https://p.example/v1",
                "claude-sonnet-5",
                "anthropic",
                OpenAiCompat::default(),
            )
        };
        let empty = crate::provider::PriceTable::from_json_str(r#"{"schema": 1, "providers": {}}"#)
            .unwrap();
        let rates_only = crate::provider::PriceTable::from_json_str(
            r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5": {"input": 1, "output": 4}}}}"#,
        )
        .unwrap();
        for table in [&empty, &rates_only] {
            assert_eq!(
                limits(&proxied().with_limits_from(table)),
                limits(&defaults)
            );
        }
    }

    /// `reprice` repeats the constructor's lookup: a first-party config gets
    /// what the installed table lists; a gateway is left alone.
    #[test]
    fn reprice_repeats_the_lookup_against_the_installed_table() {
        crate::provider::prices::enable_test_prices();
        let table = crate::provider::prices::test_prices();
        let mut config = ModelConfig::claude_sonnet_5();
        config.cost = Some(CostConfig::new(123.0, 456.0));
        assert_eq!(
            config.reprice().cost,
            table.cost("anthropic", "claude-sonnet-5")
        );
        // Not listed: `reprice` clears a cost the caller set.
        let mut unlisted = ModelConfig::anthropic("claude-x", "X");
        unlisted.cost = Some(CostConfig::new(1.0, 2.0));
        assert!(unlisted.reprice().cost.is_none());
        let mut gateway = ModelConfig::opencode_zen("claude-sonnet-5");
        gateway.cost = Some(CostConfig::new(1.0, 2.0));
        assert_eq!(gateway.reprice().cost, Some(CostConfig::new(1.0, 2.0)));
    }

    /// Every named preset gets a cost once a table lists it (here the test
    /// fixture).
    #[test]
    fn named_presets_are_priced_from_an_installed_table() {
        crate::provider::prices::enable_test_prices();
        for mc in [
            ModelConfig::claude_fable_5(),
            ModelConfig::claude_fable_5_1(),
            ModelConfig::claude_fable_5_2(),
            ModelConfig::claude_opus_5_5(),
            ModelConfig::claude_opus_5(),
            ModelConfig::claude_opus_4_8(),
            ModelConfig::claude_sonnet_5(),
            ModelConfig::claude_haiku_4_5(),
            ModelConfig::gpt_5_5(),
            ModelConfig::gpt_6_astra(),
            ModelConfig::gpt_6_sol(),
            ModelConfig::gpt_6_luna(),
            ModelConfig::meta("muse-spark-1.2", "Muse Spark 1.2"),
            ModelConfig::claude_sonnet_5_5(),
            ModelConfig::claude_haiku_5_5(),
            ModelConfig::gpt_6_1_sol(),
            ModelConfig::gemini_4_argon(),
            ModelConfig::gemini_4_carbon(),
            ModelConfig::gemini_4_neon(),
            ModelConfig::gemini_4_hydrogen(),
            ModelConfig::gemini_3_8_flash(),
            ModelConfig::grok_4_7(),
            ModelConfig::mistral_large_4(),
            ModelConfig::glm_5_3(),
            ModelConfig::glm_5_3_flash(),
            ModelConfig::qwen_3_8_max(),
            ModelConfig::qwen_3_8_flash(),
            ModelConfig::gpt_6_1_terra(),
            ModelConfig::glm_5_3_flashx(),
            ModelConfig::qwen_3_8_omni_flash(),
            ModelConfig::meta("muse-spark-1.3", "Muse Spark 1.3"),
            ModelConfig::meta("muse-wonder-1.0", "Muse Wonder 1.0"),
        ] {
            let cost = mc.cost.as_ref();
            assert!(
                cost.is_some_and(CostConfig::is_configured),
                "{} lost its price",
                mc.id
            );
        }
    }

    /// Persisted configs must keep loading across the `Option` change, and
    /// `None` must not be written as `null` (older releases would reject it).
    #[test]
    fn cost_serde_back_compat() {
        crate::provider::prices::enable_test_prices();
        let mut v = serde_json::to_value(ModelConfig::claude_sonnet_5()).unwrap();

        // A priced object round-trips to Some with its rates.
        let priced: ModelConfig = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(priced.cost.as_ref().unwrap().input_per_million, 2.0);

        // Legacy all-zero object (what pre-0.19 unpriced presets persisted)
        // meant "unknown", so it loads as None — not as a free model.
        v["cost"] = serde_json::json!({"input_per_million": 0.0, "output_per_million": 0.0});
        let legacy: ModelConfig = serde_json::from_value(v.clone()).unwrap();
        assert!(legacy.cost.is_none());

        // The documented trade-off: a free config written by this release
        // is indistinguishable from that, and also reloads as None.
        let mut free = ModelConfig::mock();
        free.cost = Some(CostConfig::new(0.0, 0.0));
        let reloaded: ModelConfig =
            serde_json::from_value(serde_json::to_value(&free).unwrap()).unwrap();
        assert!(reloaded.cost.is_none());

        // Any single non-zero rate — including only a context tier — is a
        // real price and survives.
        v["cost"] = serde_json::json!({
            "input_per_million": 0.0,
            "output_per_million": 0.0,
            "context_tiers": [{"above_prompt_tokens": 1000, "input_per_million": 1.0,
                               "output_per_million": 2.0}]
        });
        let tiered: ModelConfig = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(tiered.cost.as_ref().unwrap().context_tiers.len(), 1);

        // Missing and null both mean unknown.
        v["cost"] = serde_json::Value::Null;
        let null: ModelConfig = serde_json::from_value(v.clone()).unwrap();
        assert!(null.cost.is_none());
        v.as_object_mut().unwrap().remove("cost");
        let missing: ModelConfig = serde_json::from_value(v).unwrap();
        assert!(missing.cost.is_none());

        // None is omitted on serialize, never `null`.
        let out = serde_json::to_value(ModelConfig::deepseek("d", "D")).unwrap();
        assert!(out.get("cost").is_none(), "{out}");
    }
}

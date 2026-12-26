// Enables the `doc_cfg` feature badges on docs.rs only; a no-op on stable.
#![cfg_attr(docsrs, feature(doc_cfg))]
// wasm32 is single-threaded: `MaybeSend`/`MaybeSync` drop `Send`/`Sync` there
// on purpose (host futures are not `Send`), so an `Arc` of such a value is
// shared within one thread only. Native builds keep the lint.
#![cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]

//! **yoagent** — the agent loop for Rust.
//!
//! Stream from any LLM protocol, run tools and extensions, loop until done, natively
//! or on wasm32 (Cloudflare Workers):
//! `Prompt → LLM stream → tool execution → loop`. The loop is the product;
//! everything else is optional layers on top of it.
//!
//! # Quick start
//!
//! ```no_run
//! use yoagent::{Agent, provider::ModelConfig, tools};
//!
//! # #[cfg(feature = "native")]
//! # #[tokio::main]
//! # async fn main() {
//! // Provider is selected from the config's protocol; the API key is read
//! // from ANTHROPIC_API_KEY. Call `.with_api_key(...)` to override.
//! let mut agent = Agent::from_config(ModelConfig::claude_sonnet_5())
//!     .with_system_prompt("You are a helpful coding assistant.")
//!     .with_tools(tools::default_tools());
//!
//! let mut events = agent.prompt("List the files in the current directory").await;
//! while let Some(event) = events.recv().await {
//!     // stream text deltas, tool calls, usage — render however you like
//! }
//! agent.finish().await;
//! # }
//! # #[cfg(not(feature = "native"))]
//! # fn main() {}
//! ```
//!
//! # What's in the box
//!
//! - **The loop** ([`agent_loop()`](agent_loop())) — a stateless free function; [`Agent`] is an
//!   optional stateful wrapper (history, tool registry, steering queues).
//! - **7 provider protocols, 20+ providers** ([`provider`]) — Anthropic,
//!   OpenAI (Completions + Responses), Azure, Gemini, Vertex, Bedrock, plus
//!   OpenAI-compatible gateways (Groq, DeepSeek, xAI, OpenCode, Ollama, ...)
//!   with per-provider quirk flags.
//! - **Tools** ([`tools`]) — bash, read/write/edit file, search; add your own
//!   via the [`AgentTool`] trait. [MCP](mcp) servers and
//!   [OpenAPI specs](https://docs.rs/yoagent/latest/yoagent/openapi/index.html)
//!   (feature `openapi`) become tools transparently. A [`ToolSource`]
//!   supplies tools resolved at the start of every run — and again mid-run
//!   when it reports a change — for tool sets that change while the agent
//!   lives (plugins, MCP servers that announce a new list).
//! - **Steering** — inject guidance into a running agent ([`Agent::steer`]);
//!   picked up between tool executions (per batch under the default parallel
//!   strategy). Queue follow-ups, inspect/edit the queues.
//! - **Structured outputs** ([`Agent::prompt_structured`]) — typed,
//!   schema-validated replies, enforced natively where supported (forced
//!   tool call / `json_schema` / `responseSchema`).
//! - **Permissions** ([`ToolMiddleware`]) — async approve/deny/modify hooks
//!   gating every tool call; the mechanism behind approval prompts and
//!   policy engines (yoagent ships no policy — you install it).
//! - **Input filtering** ([`InputFilter`], [`AsyncInputFilter`]) — rewrite or
//!   reject user input before it reaches the model (PII redaction,
//!   prompt-injection guards).
//! - **Turn hooks** ([`TurnHook`]) — an async hook before every LLM request
//!   that may add one transient note to the request's latest user turn.
//! - **Decision models** (feature `decision`) — typed questions (yes/no,
//!   choice, score) answered with calibrated probabilities, e.g. TypeSafe's
//!   Jev, or any OpenAI-compatible LLM that returns logprobs; fallbacks and
//!   calibration; advisory skill/tool hints, and an opt-in, fail-closed tool
//!   gate and input guard.
//!   Off by default; nothing is sent until you pick a model.
//! - **Sub-agents** ([`SubAgentTool`]) — delegation with per-sub-agent models
//!   and [`SharedState`] for passing artifacts by reference.
//! - **GASP** (feature `gasp`) — record runs into a
//!   [GASP](https://github.com/yologdev/gasp) agent repo: append-only
//!   semantic event log, restore = clone + replay, conformance-checked in CI.
//! - **Session trees** ([`Session`]) — branching conversation history with
//!   fork, checkpoints, and JSONL persistence; edit an earlier turn and
//!   re-run without losing the original branch.
//! - **Context management** ([`context`]) — token tracking and tiered
//!   compaction so long sessions keep running.
//! - **Skills** ([`skills`]) — load `SKILL.md` files per the
//!   [AgentSkills](https://agentskills.io) standard.
//! - **Telemetry** — `tracing` spans per loop/LLM-stream/tool with token and
//!   cost fields; bridge to OpenTelemetry app-side, negligible cost otherwise.
//! - **Testing** ([`provider::mock::MockProvider`]) — script a whole multi-turn
//!   tool-calling conversation with no network. It honours the cancellation
//!   token, so abort and steering paths are testable too.
//!
//! The [book](https://yologdev.github.io/yoagent/) covers concepts and
//! provider-specific guides.

pub mod agent;
pub mod agent_loop;
pub mod context;
pub mod extension;
pub mod http;
pub mod llm_compaction;
pub mod mcp;
#[cfg(all(feature = "native", unix))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "native", unix))))]
pub mod process_group;
pub mod provider;
pub mod retry;
pub mod rt;
mod secrets;
pub mod session;
pub mod shared_state;
pub mod skills;
pub mod sub_agent;
pub mod tls;
pub mod tool_source;
pub mod tools;
pub mod types;

#[cfg(feature = "openapi")]
#[cfg_attr(docsrs, doc(cfg(feature = "openapi")))]
pub mod openapi;

#[cfg(feature = "gasp")]
#[cfg_attr(docsrs, doc(cfg(feature = "gasp")))]
pub mod gasp;

#[cfg(feature = "decision")]
#[cfg_attr(docsrs, doc(cfg(feature = "decision")))]
pub mod decision;

pub use agent::{Agent, AgentBuildError, StructuredPromptError};
pub use agent_loop::{agent_loop, agent_loop_continue};
pub use context::{CompactionStrategy, DefaultCompaction, TokenAccounting};
pub use extension::{Extension, ExtensionMode, RunHooks};
pub use llm_compaction::LlmCompaction;
pub use retry::RetryConfig;
pub use session::{Session, SessionEntry, SessionError};
pub use shared_state::SharedState;
pub use skills::SkillSet;
pub use sub_agent::SubAgentTool;
pub use tool_source::ToolSource;
pub use types::*;

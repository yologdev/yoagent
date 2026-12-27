// Enables the `doc_cfg` feature badges on docs.rs only; a no-op on stable.
#![cfg_attr(docsrs, feature(doc_cfg))]
// On wasm32 nothing is `Send` (single-threaded; see `yoagent::rt::MaybeSend`),
// so every `Arc<dyn ...>` this crate shares with yoagent trips this lint.
#![cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]

//! Run a yoagent [`Extension`](yoagent::extension::Extension) outside the
//! agent's process, in any language.
//!
//! A plugin answers requests: at each hook it declared, the loop asks it a
//! question and waits for the answer (`PROTOCOL.md`). So a plugin is called,
//! not notified: it can do what a Rust `Extension` can, and nothing more.
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use yoagent::provider::ModelConfig;
//! use yoagent::Agent;
//! use yoagent_plugins::Plugin;
//!
//! // The host builds the command: program, arguments, environment, sandbox.
//! let mut command = tokio::process::Command::new("node");
//! command.arg("policy.mjs");
//! let policy = Plugin::spawn(command).await?.required();
//! let agent = Agent::from_config(ModelConfig::mock()).with_extension(policy);
//! # let _ = agent; Ok(()) }
//! ```
//!
//! One plugin is one extension: how several plugins combine, and what a
//! failure means, are the loop's own rules for extensions. Where a hook
//! cannot answer, the plugin client refuses on its behalf: a policy that
//! cannot answer denies the call, an input check rejects the input, an
//! output filter withholds the output.
//!
//! # Parts
//!
//! - The protocol: `PROTOCOL.md`, version [`PROTOCOL`].
//! - [`Plugin`]: the client. One plugin on any [`Carrier`], as an
//!   `Extension`.
//! - [`Carrier`]: how messages reach a plugin. With the default `process`
//!   feature, [`Plugin::spawn`] starts a child process and speaks JSON lines
//!   over its standard streams. Without the feature the crate has no carrier
//!   of its own and builds for wasm32.
//! - [`conformance`] (`process` feature): checks a plugin SDK against the
//!   protocol.
//!
//! A plugin that only offers tools is better written as an MCP server; the
//! protocol exists for the hooks MCP has no place for.

mod carrier;
mod plugin;
mod reload;

#[cfg(all(feature = "process", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "process")))]
pub mod conformance;
#[cfg(all(feature = "http", not(target_arch = "wasm32")))]
mod http;
#[cfg(all(feature = "process", not(target_arch = "wasm32")))]
mod process;

pub use carrier::{Carrier, CarrierError, FromPlugin};
#[cfg(all(feature = "http", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "http")))]
pub use http::HttpOptions;
pub use plugin::{
    Hook, HookTiming, HostCall, HostError, HostFunction, Plugin, PluginError, PluginInfo,
    PluginOptions, ToolInfo, PLUGIN_LOG_TARGET, PROTOCOL,
};
#[cfg(all(feature = "process", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "process")))]
pub use process::PLUGIN_STDERR_TARGET;
pub use reload::{PluginSlot, PluginTools};

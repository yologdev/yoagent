//! How protocol messages reach a plugin.
//!
//! The protocol (`PROTOCOL.md`) is a set of requests and replies; a
//! [`Carrier`] delivers them. This crate ships the child-process carrier
//! ([`Plugin::spawn`](crate::Plugin::spawn)); anything else that can take a
//! request and return its reply can be one too.

use std::sync::Arc;

use serde_json::Value;
use yoagent::rt::{MaybeSend, MaybeSync};

/// Why a request got no result.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CarrierError {
    /// The plugin is gone for good (its process ended, its connection
    /// closed). Says why. Every later request fails the same way, and
    /// [`Carrier::closed`] says so too.
    Closed(String),
    /// This request did not get through, or what came back is not a reply;
    /// the plugin may still be there (a call to another Worker that failed,
    /// an HTTP error). Says why.
    Failed(String),
    /// The plugin answered with an error.
    Plugin {
        /// The protocol's error code.
        code: i64,
        /// The plugin's own words.
        message: String,
    },
}

impl std::fmt::Display for CarrierError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed(why) => write!(f, "the plugin is gone ({why})"),
            Self::Failed(why) => write!(f, "the request failed ({why})"),
            Self::Plugin { message, .. } => {
                write!(f, "the plugin answered with an error: {message}")
            }
        }
    }
}

impl std::error::Error for CarrierError {}

/// What a plugin sends without being asked. Given to the carrier with
/// [`Carrier::attach`].
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait FromPlugin: MaybeSend + MaybeSync {
    /// A notification from the plugin (`log`, or one this crate does not
    /// know).
    fn notification(&self, method: &str, params: &Value);

    /// A request from the plugin (`host/call`): its result, or the error
    /// to answer it with. The carrier answers the plugin with what this
    /// returns, and ends the wait (dropping this future) when the host's
    /// own request that the call belongs to (`params.during`) ends.
    async fn request(&self, method: &str, params: Value) -> Result<Value, CarrierError>;
}

/// Delivers requests to one plugin and brings their replies back.
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait Carrier: MaybeSend + MaybeSync {
    /// Send a request and wait for its reply: the `result` object, or why
    /// there is none.
    ///
    /// The caller gives up by dropping the returned future (its time ran
    /// out, or the run was cancelled). A carrier should then tell the plugin
    /// (the protocol's `cancel`) and must ignore a reply that still comes.
    /// `Drop` cannot wait: the `cancel` goes out from a queue or a spawned
    /// task. The future may also be dropped before it was ever polled, in
    /// which case nothing was sent and nothing is cancelled.
    ///
    /// Requests overlap: several may be waiting at once.
    async fn request(&self, method: &str, params: Value) -> Result<Value, CarrierError>;

    /// Send a notification. Nothing waits on it and a failure to deliver is
    /// not reported. The default drops it.
    fn notify(&self, _method: &str, _params: Value) {}

    /// Whether [`notify`](Self::notify) reaches the plugin. A plugin on a
    /// carrier that answers `false` is sent no events.
    fn carries_notifications(&self) -> bool {
        false
    }

    /// Where to hand what the plugin sends on its own. Called once, before
    /// `initialize`. The default keeps nothing, for a carrier whose plugin
    /// can only answer.
    fn attach(&self, _receiver: Arc<dyn FromPlugin>) {}

    /// Why the plugin is gone, once it is.
    fn closed(&self) -> Option<String> {
        None
    }

    /// End the plugin: tell it to stop in the carrier's own way, wait at
    /// most `grace` for it to go, then stop it by force. Requests still
    /// waiting fail. The default does nothing, for a carrier that owns
    /// nothing to end (an object, a URL).
    async fn close(&self, _grace: std::time::Duration) {}
}

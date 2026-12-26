//! A JavaScript object as a yoagent plugin.
//!
//! A [plugin](yoagent_plugins) is an `Extension` whose hooks something
//! outside the agent answers. Natively that is a child process. In a Worker
//! it is an object with one function, `send(message)`, which takes a
//! protocol message and resolves to its reply (the protocol's "Object"
//! carrier, in yoagent-plugins' `PROTOCOL.md`). The JavaScript SDK's
//! `createPlugin` makes such an object:
//!
//! ```js
//! import { createPlugin } from "./yoagent-plugin.mjs";
//! export const policy = createPlugin({
//!   name: "no-shell",
//!   hooks: {
//!     beforeTool: ({ call }) =>
//!       call.name === "bash" ? { decision: "deny", reason: "no shell here" } : { decision: "allow" },
//!   },
//! });
//! ```
//!
//! ```ignore
//! // `policy` reaches Rust as a JsValue (an import, an argument, `env.X`).
//! let plugin = yoagent_workers::plugin::connect(policy).await?.required();
//! let agent = Agent::from_provider(provider, config).with_extension(plugin);
//! ```
//!
//! The same call takes anything that has `send`: a service binding or a
//! Durable Object stub whose class has a `send(message)` method, or the
//! entrypoint of a Worker loaded at run time. Messages are JSON data, so
//! they survive the copy to another Worker.
//!
//! What a failure means is the protocol's: a policy that cannot answer
//! denies the call, an input check rejects, an output filter withholds. An
//! object that throws, rejects or answers something that is not the reply
//! has not answered.
//!
//! Like every binding, an object from `env` belongs to one request: connect
//! inside the handler.

use std::cell::Cell;
use std::sync::Arc;

use js_sys::{Function, Promise, JSON};
use serde_json::{json, Value};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;
use yoagent_plugins::{Carrier, CarrierError};

pub use yoagent_plugins::{Hook, Plugin, PluginError, PluginInfo, PluginOptions, ToolInfo};

use crate::ai::describe;

/// Take the plugin behind `object` into use: send it `initialize` and read
/// what it is. `object` is anything with a `send(message)` function.
pub async fn connect(object: impl Into<JsValue>) -> Result<Plugin, PluginError> {
    connect_with(object, PluginOptions::new()).await
}

/// [`connect`], with options (tools only, the time `initialize` may take).
pub async fn connect_with(
    object: impl Into<JsValue>,
    options: PluginOptions,
) -> Result<Plugin, PluginError> {
    // Not `Send`: on wasm32 nothing is, and the plugin's traits do not ask.
    #[allow(clippy::arc_with_non_send_sync)]
    let carrier = Arc::new(ObjectCarrier::new(object));
    Plugin::connect_with(carrier, options).await
}

/// The protocol's "Object" carrier: each message is one call of the
/// object's `send`.
pub struct ObjectCarrier {
    object: JsValue,
    /// `(object, message) => object.send(message)`: a member call, so a
    /// stub's `send` runs as the stub's.
    call: Function,
    next_id: Cell<u64>,
}

impl ObjectCarrier {
    /// A carrier for `object`. Nothing is called yet: an object without
    /// `send` fails its first request, which is `initialize`.
    pub fn new(object: impl Into<JsValue>) -> Self {
        Self {
            object: object.into(),
            call: Function::new_with_args("object, message", "return object.send(message);"),
            next_id: Cell::new(1),
        }
    }

    /// Call `send` with `message`. `Err`: it threw, or the message could not
    /// be made.
    fn send(&self, message: &Value) -> Result<JsValue, String> {
        let message = JSON::parse(&message.to_string()).map_err(|e| describe(&e))?;
        self.call
            .call2(&JsValue::NULL, &self.object, &message)
            .map_err(|e| describe(&e))
    }
}

/// Tells the plugin when the host stops waiting for a request.
struct GiveUp<'a> {
    carrier: &'a ObjectCarrier,
    id: u64,
    answered: bool,
}

impl Drop for GiveUp<'_> {
    fn drop(&mut self) {
        if !self.answered {
            self.carrier.notify("cancel", json!({"id": self.id}));
        }
    }
}

#[async_trait::async_trait(?Send)]
impl Carrier for ObjectCarrier {
    async fn request(&self, method: &str, params: Value) -> Result<Value, CarrierError> {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let returned = self
            .send(&json!({"id": id, "method": method, "params": params}))
            .map_err(CarrierError::Failed)?;
        let mut waiting = GiveUp {
            carrier: self,
            id,
            answered: false,
        };
        let reply = JsFuture::from(Promise::resolve(&returned)).await;
        waiting.answered = true;
        let reply = reply.map_err(|e| CarrierError::Failed(describe(&e)))?;
        // Through JSON: a reply is JSON data, and anything else in it (a
        // function, a cycle) is not a reply.
        let reply: Value = JSON::stringify(&reply)
            .ok()
            .and_then(|text| text.as_string())
            .and_then(|text| serde_json::from_str(&text).ok())
            .ok_or_else(|| CarrierError::Failed("`send` did not resolve to a reply".into()))?;
        if reply.get("id") != Some(&json!(id)) {
            return Err(CarrierError::Failed(
                "`send` did not resolve to this request's reply".into(),
            ));
        }
        match reply.get("error").filter(|error| !error.is_null()) {
            Some(error) => Err(CarrierError::Plugin {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(-32000),
                message: match error.get("message").and_then(Value::as_str) {
                    Some(message) => message.to_string(),
                    None => error.as_str().unwrap_or("(no message)").to_string(),
                },
            }),
            None => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
        }
    }

    fn notify(&self, method: &str, params: Value) {
        match self.send(&json!({"method": method, "params": params})) {
            // Its outcome is ignored, but a rejection must have a taker.
            Ok(returned) => wasm_bindgen_futures::spawn_local(async move {
                let _ = JsFuture::from(Promise::resolve(&returned)).await;
            }),
            Err(why) => tracing::debug!(method, "a notification to a plugin failed: {why}"),
        }
    }

    fn carries_notifications(&self) -> bool {
        true
    }
}

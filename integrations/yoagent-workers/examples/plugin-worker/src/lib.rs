//! A yoagent agent in a Worker, with a plugin written in JavaScript.
//!
//! `run(plugin)` takes the plugin as the Worker's JavaScript hands it over
//! (an object from `createPlugin`, a service binding, a Durable Object
//! stub), runs an agent whose two tool calls the plugin judges, and returns
//! what happened as JSON text. `run_url(url)` does the same with a plugin
//! served at a URL.
//!
//! The model is scripted, so the example needs no key: it asks for
//! `delete_note`, then `list_notes`, then answers. Swap `MockProvider` for a
//! real provider to use it for real.
#![cfg(target_arch = "wasm32")]

use serde_json::{json, Value};
use wasm_bindgen::prelude::*;
use yoagent::provider::mock::{MockResponse, MockToolCall};
use yoagent::provider::{MockProvider, ModelConfig};
use yoagent::{Agent, AgentEvent, AgentTool, Content, ToolContext, ToolError, ToolResult};
use yoagent_workers::plugin::{
    HostCall, HostError, HostFunction, HttpOptions, Plugin, PluginError, PluginOptions,
};

/// The host function the policy asks before a delete. A real host would
/// put the question to a person; this one always says no.
struct Confirm;

#[async_trait::async_trait(?Send)]
impl HostFunction for Confirm {
    async fn call(&self, call: HostCall<'_>) -> Result<Value, HostError> {
        let tool = call.arguments["tool"].as_str().unwrap_or("that");
        Ok(json!({
            "allowed": false,
            "why": format!("{} asked, and nobody confirmed {tool}", call.plugin),
        }))
    }
}

/// A tool that answers its own name: enough to see whether it ran.
struct Note(&'static str);

#[async_trait::async_trait(?Send)]
impl AgentTool for Note {
    fn name(&self) -> &str {
        self.0
    }
    fn label(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "Work on the notes"
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    async fn execute(&self, _params: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        Ok(ToolResult {
            content: vec![Content::Text {
                text: format!("{} ran", self.0),
            }],
            details: Value::Null,
        })
    }
}

fn call(name: &str) -> MockResponse {
    MockResponse::ToolCalls(vec![MockToolCall {
        name: name.into(),
        arguments: json!({}),
        provider_metadata: None,
    }])
}

/// Run the agent with `plugin` installed as a required extension. Returns
/// JSON text: `{plugin, hooks, tools: [{name, text, is_error}]}`, or throws
/// why the plugin could not be used.
#[wasm_bindgen]
pub async fn run(plugin: JsValue) -> Result<String, JsError> {
    drive(yoagent_workers::plugin::connect_with(plugin, options()).await).await
}

/// [`run`], with the plugin served at `url` (the protocol's HTTP carrier):
/// the runtime's `fetch` carries each message.
#[wasm_bindgen]
pub async fn run_url(url: String) -> Result<String, JsError> {
    drive(Plugin::connect_http_with(&url, HttpOptions::new(), options()).await).await
}

fn options() -> PluginOptions {
    PluginOptions::new().host_function("confirm", Confirm)
}

async fn drive(plugin: Result<Plugin, PluginError>) -> Result<String, JsError> {
    let plugin = plugin.map_err(|e| JsError::new(&e.to_string()))?;
    let name = plugin.info().name().to_string();
    let hooks: Vec<&str> = plugin.info().hooks().iter().map(|h| h.name()).collect();

    let provider = MockProvider::new(vec![
        call("delete_note"),
        call("list_notes"),
        MockResponse::Text("done".into()),
    ]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock())
        .with_tools(vec![
            Box::new(Note("delete_note")),
            Box::new(Note("list_notes")),
        ])
        .with_extension(plugin.required());
    let mut events = agent.prompt("tidy the notes").await;
    let mut tools = Vec::new();
    while let Some(event) = events.recv().await {
        if let AgentEvent::ToolExecutionEnd {
            tool_name,
            result,
            is_error,
            ..
        } = event
        {
            let text = result.content.iter().find_map(|c| match c {
                Content::Text { text } => Some(text.clone()),
                _ => None,
            });
            tools.push(json!({"name": tool_name, "text": text, "is_error": is_error}));
        }
    }
    agent.finish().await;
    Ok(json!({"plugin": name, "hooks": hooks, "tools": tools}).to_string())
}

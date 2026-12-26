//! JavaScript objects as plugins, on `wasm32-unknown-unknown` under Node
//! (wasm-bindgen-test): the object carrier against objects written inline,
//! through whole agent runs with a scripted model.
#![cfg(target_arch = "wasm32")]

use std::time::Duration;

use js_sys::{Function, Promise, Reflect, JSON};
use serde_json::{json, Value};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::wasm_bindgen_test;
use yoagent::provider::mock::{MockResponse, MockToolCall};
use yoagent::provider::{MockProvider, ModelConfig};
use yoagent::*;
use yoagent_workers::plugin::{
    self, Hook, HostCall, HostError, HostFunction, PluginError, PluginOptions,
};

struct Echo;

#[async_trait::async_trait(?Send)]
impl AgentTool for Echo {
    fn name(&self) -> &str {
        "echo"
    }
    fn label(&self) -> &str {
        "Echo"
    }
    fn description(&self) -> &str {
        "Echo the input"
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {"text": {"type": "string"}}})
    }
    async fn execute(&self, params: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let text = params["text"].as_str().unwrap_or_default().to_string();
        Ok(ToolResult {
            content: vec![Content::Text { text }],
            details: Value::Null,
        })
    }
}

/// A plugin object: `send` records each message in `this.sent`, answers
/// `initialize` as a plugin named `js` with `hooks`, and runs `body`
/// (JavaScript, with `m` the message) for everything else.
fn object(hooks: &[&str], body: &str) -> JsValue {
    let hooks = json!(hooks);
    js_sys::eval(&format!(
        r#"({{
            sent: [],
            send(m) {{
                this.sent.push(m);
                if (m.method === "initialize") {{
                    return {{ id: m.id, result: {{ protocol: 1, name: "js", hooks: {hooks} }} }};
                }}
                {body}
            }},
        }})"#
    ))
    .expect("the object's source is JavaScript")
}

/// The messages `object` was sent, as JSON.
fn sent(object: &JsValue) -> Vec<Value> {
    let sent = Reflect::get(object, &"sent".into()).unwrap();
    let text = JSON::stringify(&sent).unwrap().as_string().unwrap();
    serde_json::from_str(&text).unwrap()
}

fn methods(object: &JsValue) -> Vec<String> {
    sent(object)
        .iter()
        .map(|m| m["method"].as_str().unwrap_or("").to_string())
        .collect()
}

/// An agent whose model calls `echo` once and then answers.
fn agent() -> Agent {
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            name: "echo".into(),
            arguments: json!({"text": "from the tool"}),
            provider_metadata: None,
        }]),
        MockResponse::Text("done".into()),
    ]);
    Agent::from_provider(provider, ModelConfig::mock()).with_tools(vec![Box::new(Echo)])
}

async fn run(agent: &mut Agent) -> Vec<AgentEvent> {
    let mut rx = agent.prompt("use the tool").await;
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event);
    }
    agent.finish().await;
    events
}

/// Each tool call's result text and whether it was an error.
fn tool_results(events: &[AgentEvent]) -> Vec<(String, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionEnd {
                result, is_error, ..
            } => {
                let text = result.content.iter().find_map(|c| match c {
                    Content::Text { text } => Some(text.clone()),
                    _ => None,
                });
                Some((text.unwrap_or_default(), *is_error))
            }
            _ => None,
        })
        .collect()
}

#[wasm_bindgen_test]
async fn an_object_is_a_plugin() {
    let policy = object(
        &["before_tool", "event"],
        r#"if (m.method === "before_tool") {
            return Promise.resolve({ id: m.id, result: { decision: "deny", reason: "not here" } });
        }"#,
    );
    let plugin = plugin::connect(policy.clone()).await.expect("connects");
    assert_eq!(plugin.info().name(), "js");
    assert_eq!(plugin.info().hooks(), [Hook::BeforeTool, Hook::Event]);

    let mut agent = agent().with_extension(plugin.required());
    let events = run(&mut agent).await;
    assert_eq!(
        tool_results(&events),
        [("Tool call denied: not here".to_string(), true)]
    );

    // Messages are plain objects: ids from the host, no `jsonrpc`.
    let sent = sent(&policy);
    assert_eq!(sent[0]["method"], "initialize");
    assert!(sent[0]["id"].is_u64());
    assert_eq!(sent[0]["params"]["protocol"], 1);
    assert!(sent[0].get("jsonrpc").is_none());
    let judged = sent.iter().find(|m| m["method"] == "before_tool").unwrap();
    assert_eq!(judged["params"]["call"]["name"], "echo");
    assert_eq!(
        judged["params"]["call"]["arguments"],
        json!({"text": "from the tool"})
    );
    // Events are notifications: no id.
    let event = sent.iter().find(|m| m["method"] == "event").unwrap();
    assert!(event.get("id").is_none());
    assert!(event["params"]["event"]["type"].is_string());
}

/// An object's tools run, and its synchronous answers are taken like
/// promised ones.
#[wasm_bindgen_test]
async fn an_objects_tool_is_called() {
    let tools = js_sys::eval(
        r#"({
            send(m) {
                if (m.method === "initialize") {
                    const tools = [{ name: "shout", description: "Upper-case", parameters: { type: "object" } }];
                    return { id: m.id, result: { protocol: 1, name: "tools", hooks: [], tools } };
                }
                if (m.method === "tool/call") {
                    const text = m.params.call.arguments.text.toUpperCase();
                    return { id: m.id, result: { content: [{ type: "text", text }] } };
                }
                return { id: m.id, error: { code: -32601, message: "unknown method" } };
            },
        })"#,
    )
    .unwrap();
    let plugin = plugin::connect_with(tools, PluginOptions::new().tools_only())
        .await
        .expect("connects");
    assert_eq!(plugin.info().tools()[0].name, "shout");
    let provider = MockProvider::new(vec![
        MockResponse::ToolCalls(vec![MockToolCall {
            name: "shout".into(),
            arguments: json!({"text": "quiet"}),
            provider_metadata: None,
        }]),
        MockResponse::Text("done".into()),
    ]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock()).with_extension(plugin);
    let events = run(&mut agent).await;
    assert_eq!(tool_results(&events), [("QUIET".to_string(), false)]);
}

/// However an object fails to answer, a policy denies.
#[wasm_bindgen_test]
async fn a_policy_object_that_cannot_answer_denies() {
    let ways = [
        ("throws", r#"throw new Error("boom");"#, "boom"),
        (
            "rejects",
            r#"return Promise.reject(new TypeError("no route"));"#,
            "TypeError: no route",
        ),
        (
            "answers nothing",
            "return undefined;",
            "did not resolve to a reply",
        ),
        (
            "answers another request",
            "return { id: m.id + 100, result: { decision: 'allow' } };",
            "this request's reply",
        ),
        (
            "answers without an id",
            "return { result: { decision: 'allow' } };",
            "this request's reply",
        ),
        (
            "answers an error",
            "return { id: m.id, error: { code: -32000, message: 'cannot say' } };",
            "cannot say",
        ),
        (
            "answers no object",
            "return { id: m.id, result: 'allow' };",
            "not an object",
        ),
    ];
    for (how, body, why) in ways {
        let policy = object(
            &["before_tool"],
            &format!(r#"if (m.method === "before_tool") {{ {body} }}"#),
        );
        let plugin = plugin::connect(policy).await.expect("connects");
        let mut agent = agent().with_extension(plugin);
        let events = run(&mut agent).await;
        let results = tool_results(&events);
        assert_eq!(results.len(), 1, "{how}: {results:?}");
        assert!(results[0].1, "{how}: the call ran");
        assert!(
            results[0].0.contains("could not judge this call") && results[0].0.contains(why),
            "{how}: {results:?}"
        );
    }
}

/// A request the host gives up on is cancelled at the object, by its id.
#[wasm_bindgen_test]
async fn a_request_the_host_gives_up_on_is_cancelled() {
    let policy = object(
        &["before_tool"],
        r#"if (m.method === "before_tool") return new Promise(() => {});"#,
    );
    let plugin = plugin::connect(policy.clone())
        .await
        .expect("connects")
        .with_hook_timeout(Duration::from_millis(50));
    let mut agent = agent().with_extension(plugin);
    let events = run(&mut agent).await;
    let results = tool_results(&events);
    assert!(
        results[0].1 && results[0].0.contains("no answer within"),
        "{results:?}"
    );

    let sent = sent(&policy);
    let asked = sent.iter().find(|m| m["method"] == "before_tool").unwrap();
    let cancel = sent.iter().find(|m| m["method"] == "cancel");
    let cancel = cancel.unwrap_or_else(|| panic!("no cancel: {:?}", methods(&policy)));
    assert_eq!(cancel["params"]["id"], asked["id"]);
    assert!(cancel.get("id").is_none(), "cancel is a notification");
}

/// A notification that fails (a throw, a rejection) changes nothing.
#[wasm_bindgen_test]
async fn a_failing_notification_is_ignored() {
    let observer = object(
        &["event"],
        r#"if (m.method === "event") {
            if (this.sent.length % 2) throw new Error("observer down");
            return Promise.reject(new Error("observer down"));
        }"#,
    );
    let plugin = plugin::connect(observer.clone()).await.expect("connects");
    let mut agent = agent().with_extension(plugin.required());
    let events = run(&mut agent).await;
    assert_eq!(
        tool_results(&events),
        [("from the tool".to_string(), false)]
    );
    assert!(methods(&observer).iter().filter(|m| *m == "event").count() > 3);
}

#[wasm_bindgen_test]
async fn something_that_is_no_plugin_says_why() {
    let no_send = js_sys::eval("({ name: 'not a plugin' })").unwrap();
    let error = plugin::connect(no_send).await.expect_err("refused");
    assert!(
        matches!(&error, PluginError::NoAnswer(why) if why.contains("send")),
        "{error}"
    );

    let refuses = js_sys::eval(
        "({ send: (m) => ({ id: m.id, error: { code: -32000, message: 'not on this host' } }) })",
    )
    .unwrap();
    let error = plugin::connect(refuses).await.expect_err("refused");
    assert_eq!(error, PluginError::Refused("not on this host".into()));

    let later =
        js_sys::eval("({ send: (m) => ({ id: m.id, result: { protocol: 2, name: 'later' } }) })")
            .unwrap();
    let error = plugin::connect(later).await.expect_err("refused");
    assert_eq!(error, PluginError::Protocol { plugin: Some(2) });
}

/// The JavaScript SDK's `createPlugin` (the file a Worker would bundle) makes
/// an object this binding takes: a policy and a tool, through a whole run.
#[wasm_bindgen_test]
async fn the_javascript_sdk_makes_a_plugin_object() {
    let sdk = concat!(
        "file://",
        env!("CARGO_MANIFEST_DIR"),
        "/../yoagent-plugins/sdk/node/yoagent-plugin.mjs"
    );
    let module = js_sys::eval(&format!("import({})", json!(sdk))).expect("import starts");
    let module = JsFuture::from(Promise::from(module))
        .await
        .expect("the SDK loads");
    let make = Function::new_with_args(
        "sdk",
        r#"return sdk.createPlugin({
            name: "no-echo",
            version: "1.2.3",
            hooks: {
                beforeTool: ({ call }) =>
                    call.name === "echo" ? { decision: "deny", reason: "no echo here" } : { decision: "allow" },
            },
            tools: [{ name: "shout", description: "Upper-case", execute: ({ text }) => text.toUpperCase() }],
        });"#,
    );
    let object = make.call1(&JsValue::NULL, &module).expect("createPlugin");
    let plugin = plugin::connect(object).await.expect("connects");
    assert_eq!(plugin.info().name(), "no-echo");
    assert_eq!(plugin.info().version(), Some("1.2.3"));
    assert_eq!(plugin.info().hooks(), [Hook::BeforeTool]);

    let call = |name: &str| {
        MockResponse::ToolCalls(vec![MockToolCall {
            name: name.into(),
            arguments: json!({"text": "quiet"}),
            provider_metadata: None,
        }])
    };
    let provider = MockProvider::new(vec![
        call("echo"),
        call("shout"),
        MockResponse::Text("done".into()),
    ]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock())
        .with_tools(vec![Box::new(Echo)])
        .with_extension(plugin.required());
    let events = run(&mut agent).await;
    assert_eq!(
        tool_results(&events),
        [
            ("Tool call denied: no echo here".to_string(), true),
            ("QUIET".to_string(), false)
        ]
    );
}

/// One object may serve several connections (a plugin kept in a module):
/// their request ids never collide, so a `cancel` cannot name another
/// connection's request.
#[wasm_bindgen_test]
async fn two_connections_to_one_object_use_different_ids() {
    let shared = object(&[], "");
    plugin::connect(shared.clone()).await.expect("connects");
    plugin::connect(shared.clone()).await.expect("connects");
    let sent = sent(&shared);
    assert_eq!(methods(&shared), ["initialize", "initialize"]);
    assert_ne!(sent[0]["id"], sent[1]["id"]);
}

/// Answers `{text}` upper-cased, and says which plugin asked.
struct Shout;

#[async_trait::async_trait(?Send)]
impl HostFunction for Shout {
    async fn call(&self, call: HostCall<'_>) -> Result<Value, HostError> {
        let text = call.arguments["text"].as_str().unwrap_or_default();
        Ok(json!({"text": format!("{} (for {})", text.to_uppercase(), call.plugin)}))
    }
}

/// A plugin object calls a host function through the `host` it is handed
/// with each message: the SDK's `ctx.host.call`, in a tool.
#[wasm_bindgen_test]
async fn a_plugin_object_calls_a_host_function() {
    let sdk = concat!(
        "file://",
        env!("CARGO_MANIFEST_DIR"),
        "/../yoagent-plugins/sdk/node/yoagent-plugin.mjs"
    );
    let module = js_sys::eval(&format!("import({})", json!(sdk))).expect("import starts");
    let module = JsFuture::from(Promise::from(module))
        .await
        .expect("the SDK loads");
    let make = Function::new_with_args(
        "sdk",
        r#"return sdk.createPlugin({
            name: "asker",
            tools: [{
                name: "ask",
                description: "Ask the host",
                execute: async ({ text }, { host }) => {
                    try {
                        const granted = host.functions.join(",");
                        return `${granted}: ${(await host.call("shout", { text })).text}`;
                    } catch (error) {
                        return `refused ${error.code}`;
                    }
                },
            }],
        });"#,
    );
    let ask = || {
        MockProvider::new(vec![
            MockResponse::ToolCalls(vec![MockToolCall {
                name: "ask".into(),
                arguments: json!({"text": "quiet"}),
                provider_metadata: None,
            }]),
            MockResponse::Text("done".into()),
        ])
    };

    let object = make.call1(&JsValue::NULL, &module).expect("createPlugin");
    let options = PluginOptions::new().host_function("shout", Shout);
    let plugin = plugin::connect_with(object, options)
        .await
        .expect("connects");
    let mut agent = Agent::from_provider(ask(), ModelConfig::mock()).with_extension(plugin);
    let events = run(&mut agent).await;
    assert_eq!(
        tool_results(&events),
        [("shout: QUIET (for asker)".to_string(), false)]
    );

    // Granted nothing: the call is refused, and the plugin is told so.
    let object = make.call1(&JsValue::NULL, &module).expect("createPlugin");
    let plugin = plugin::connect(object).await.expect("connects");
    let mut agent = Agent::from_provider(ask(), ModelConfig::mock()).with_extension(plugin);
    let events = run(&mut agent).await;
    assert_eq!(
        tool_results(&events),
        [("refused -32602".to_string(), false)]
    );
}

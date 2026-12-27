//! The host's side of the protocol, against a scripted plugin on an
//! in-memory carrier: what is sent, and what each way of failing means
//! (`PROTOCOL.md`, "Failure"). No process and no feature needed.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use serde_json::{json, Value};
use yoagent::*;
use yoagent_plugins::{Carrier, CarrierError, Hook, Plugin, PluginError, PluginOptions};

/// How the scripted plugin answers a method.
#[derive(Clone)]
enum Answer {
    Result(Value),
    Error(&'static str),
    /// Never answers.
    Hang,
    /// The plugin is gone.
    Gone,
}

struct Scripted {
    answers: Mutex<HashMap<String, Answer>>,
    requests: Mutex<Vec<(String, Value)>>,
    notifications: Mutex<Vec<(String, Value)>>,
    /// Methods whose request the host gave up on.
    given_up: Mutex<Vec<String>>,
    notifies: bool,
}

struct Waiting<'a> {
    plugin: &'a Scripted,
    method: String,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.plugin
            .given_up
            .lock()
            .unwrap()
            .push(self.method.clone());
    }
}

#[async_trait::async_trait]
impl Carrier for Scripted {
    async fn request(&self, method: &str, params: Value) -> Result<Value, CarrierError> {
        self.requests
            .lock()
            .unwrap()
            .push((method.to_string(), params));
        let answer = self.answers.lock().unwrap().get(method).cloned();
        match answer.unwrap_or(Answer::Result(json!({}))) {
            Answer::Result(result) => Ok(result),
            Answer::Error(message) => Err(CarrierError::Plugin {
                code: -32000,
                message: message.to_string(),
            }),
            Answer::Gone => Err(CarrierError::Closed("it exited".into())),
            Answer::Hang => {
                let _waiting = Waiting {
                    plugin: self,
                    method: method.to_string(),
                };
                std::future::pending().await
            }
        }
    }

    fn notify(&self, method: &str, params: Value) {
        self.notifications
            .lock()
            .unwrap()
            .push((method.to_string(), params));
    }

    fn carries_notifications(&self) -> bool {
        self.notifies
    }
}

impl Scripted {
    fn new(initialize: Value, answers: &[(&str, Answer)]) -> Arc<Self> {
        let mut all: HashMap<String, Answer> = answers
            .iter()
            .map(|(method, answer)| (method.to_string(), answer.clone()))
            .collect();
        all.insert("initialize".into(), Answer::Result(initialize));
        Arc::new(Self {
            answers: Mutex::new(all),
            requests: Mutex::default(),
            notifications: Mutex::default(),
            given_up: Mutex::default(),
            notifies: true,
        })
    }

    fn methods(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests.iter().map(|(method, _)| method.clone()).collect()
    }

    fn params(&self, method: &str) -> Value {
        let requests = self.requests.lock().unwrap();
        let found = requests.iter().find(|(m, _)| m == method);
        found
            .unwrap_or_else(|| panic!("no {method} request"))
            .1
            .clone()
    }
}

fn hello(hooks: &[&str]) -> Value {
    json!({"protocol": 1, "name": "scripted", "hooks": hooks})
}

/// A plugin named `scripted` with `hooks`, answering as `answers` say (and
/// `{}` to anything else).
async fn plugin(hooks: &[&str], answers: &[(&str, Answer)]) -> (Plugin, Arc<Scripted>) {
    let carrier = Scripted::new(hello(hooks), answers);
    let plugin = Plugin::connect(carrier.clone()).await.expect("connects");
    (
        plugin.with_hook_timeout(Duration::from_millis(200)),
        carrier,
    )
}

/// The ways a hook can fail to answer usably.
fn failures() -> Vec<(&'static str, Answer)> {
    vec![
        ("an error", Answer::Error("no")),
        ("no answer", Answer::Hang),
        ("gone", Answer::Gone),
        ("not an object", Answer::Result(json!("allow"))),
        (
            "an unknown decision",
            Answer::Result(json!({"decision": "perhaps"})),
        ),
        ("nothing decided", Answer::Result(json!({}))),
    ]
}

fn one_call() -> Vec<yoagent::provider::mock::MockResponse> {
    vec![call("own_echo", json!({"text": "hi there"})), text("done")]
}

#[tokio::test(start_paused = true)]
async fn a_policy_that_cannot_answer_denies() {
    let mut ways = failures();
    ways.push((
        "a rewrite without arguments",
        Answer::Result(json!({"decision": "modify"})),
    ));
    ways.push((
        "a rewrite to null",
        Answer::Result(json!({"decision": "modify", "arguments": null})),
    ));
    for (how, answer) in ways {
        for required in [true, false] {
            let hanging = matches!(answer, Answer::Hang);
            let (plugin, carrier) =
                plugin(&["before_tool"], &[("before_tool", answer.clone())]).await;
            let plugin = if required { plugin.required() } else { plugin };
            let (agent, _) = scripted(one_call());
            let mut agent = agent.with_extension(plugin);
            let events = run(&mut agent, "go").await;
            let results = tool_results(&events);
            assert_eq!(results.len(), 1, "{how}: {results:?}");
            assert!(results[0].1, "{how}: the call ran");
            assert!(
                results[0]
                    .0
                    .contains("plugin scripted could not judge this call"),
                "{how}: {results:?}"
            );
            let (stop, error) = final_assistant(&events);
            if required {
                assert_eq!(stop, StopReason::Error, "{how}: {error:?}");
                let error = error.unwrap_or_default();
                assert!(error.contains("before_tool"), "{how}: {error}");
            } else {
                assert_eq!(stop, StopReason::Stop, "{how}: {error:?}");
            }
            let given_up = carrier.given_up.lock().unwrap().clone();
            assert_eq!(given_up.len(), usize::from(hanging), "{how}: {given_up:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_input_check_that_cannot_answer_rejects() {
    for (how, answer) in failures() {
        for required in [true, false] {
            let (plugin, _) = plugin(&["input"], &[("input", answer.clone())]).await;
            let plugin = if required { plugin.required() } else { plugin };
            let (agent, requests) = scripted(vec![text("never sent")]);
            let mut agent = agent.with_extension(plugin);
            let events = run(&mut agent, "go").await;
            assert!(
                requests.lock().unwrap().is_empty(),
                "{how} required={required}: the model was asked"
            );
            let reason = rejection(&events);
            assert!(
                reason.as_deref().is_some_and(|r| r.starts_with("input: ")),
                "{how} required={required}: {reason:?}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_output_filter_that_cannot_answer_withholds() {
    let ways = vec![
        ("an error", Answer::Error("no")),
        ("no answer", Answer::Hang),
        ("gone", Answer::Gone),
        ("not an object", Answer::Result(json!([]))),
        (
            "content that is no list",
            Answer::Result(json!({"content": "hi"})),
        ),
        (
            "a block that is neither text nor image",
            Answer::Result(json!({"content": [
                {"type": "toolCall", "id": "x", "name": "bash", "arguments": {}}
            ]})),
        ),
        (
            "half an answer",
            Answer::Result(json!({
                "content": [{"type": "text", "text": "edited"}],
                "is_error": "no"
            })),
        ),
    ];
    for (how, answer) in ways {
        for (required, filters) in [(false, true), (true, true), (false, false)] {
            let carrier = Scripted::new(
                json!({"protocol": 1, "name": "scripted", "hooks": ["after_tool"], "filters_tool_output": filters}),
                &[("after_tool", answer.clone())],
            );
            let plugin = Plugin::connect(carrier)
                .await
                .expect("connects")
                .with_hook_timeout(Duration::from_millis(200));
            let plugin = if required { plugin.required() } else { plugin };
            let (agent, _) = scripted(one_call());
            let mut agent = agent.with_extension(plugin);
            let events = run(&mut agent, "go").await;
            let results = tool_results(&events);
            let which = format!("{how} required={required} filters={filters}");
            assert_eq!(results.len(), 1, "{which}");
            assert!(
                !results[0].0.contains("hi there") && !results[0].0.contains("edited"),
                "{which}: the output got out: {results:?}"
            );
            let (stop, error) = final_assistant(&events);
            if required {
                assert_eq!(stop, StopReason::Error, "{which}: {error:?}");
            } else {
                assert_eq!(stop, StopReason::Stop, "{which}: {error:?}");
            }
        }
    }
}

/// `fail` is the plugin's own word for "this run must not go on". It is
/// subject to the mode like any failure: an advisory plugin's is logged.
#[tokio::test]
async fn an_advisory_plugins_fail_does_not_end_the_run() {
    for hook in ["before_model", "stop"] {
        for required in [true, false] {
            let fail = Answer::Result(json!({"decision": "fail", "reason": "not like this"}));
            let (plugin, _) = plugin(&[hook], &[(hook, fail)]).await;
            let plugin = if required { plugin.required() } else { plugin };
            let (agent, _) = scripted(vec![text("done")]);
            let mut agent = agent.with_extension(plugin);
            let events = run(&mut agent, "go").await;
            let (stop, error) = final_assistant(&events);
            if required {
                assert_eq!(stop, StopReason::Error, "{hook}");
                assert!(
                    error.unwrap_or_default().contains("not like this"),
                    "{hook}"
                );
            } else {
                assert_eq!(stop, StopReason::Stop, "{hook}: {error:?}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_turn_or_stop_hook_that_cannot_answer_follows_the_mode() {
    for hook in ["before_model", "stop", "run"] {
        let method = if hook == "run" { "run/start" } else { hook };
        let mut ways = failures();
        // A decision without the text it is for is not one.
        match hook {
            "before_model" => ways.push((
                "a note without text",
                Answer::Result(json!({"decision": "note"})),
            )),
            "stop" => ways.push((
                "a continue without text",
                Answer::Result(json!({"decision": "continue", "text": ""})),
            )),
            _ => ways.push((
                "tools that are no list",
                Answer::Result(json!({"tools": "all of them"})),
            )),
        }
        for (how, answer) in ways {
            // Any object without `tools` is a valid answer to `run/start`.
            let no_tools = |answer: &Value| answer.get("tools").is_none();
            if hook == "run" && matches!(&answer, Answer::Result(v) if v.is_object() && no_tools(v))
            {
                continue;
            }
            for required in [true, false] {
                let (plugin, _) = plugin(&[hook], &[(method, answer.clone())]).await;
                let plugin = if required { plugin.required() } else { plugin };
                let (agent, requests) = scripted(vec![text("done")]);
                let mut agent = agent.with_extension(plugin);
                let events = run(&mut agent, "go").await;
                let (stop, error) = final_assistant(&events);
                let asked = requests.lock().unwrap().len();
                if required {
                    assert_eq!(stop, StopReason::Error, "{hook} {how}: {error:?}");
                    let error = error.unwrap_or_default();
                    assert!(error.contains(method), "{hook} {how}: {error}");
                } else {
                    assert_eq!(stop, StopReason::Stop, "{hook} {how}: {error:?}");
                    assert_eq!(asked, 1, "{hook} {how}: the run went on");
                }
            }
        }
    }
}

#[tokio::test]
async fn a_plugins_decisions_are_applied() {
    let (plugin, carrier) = plugin(
        &[
            "run",
            "input",
            "before_model",
            "before_tool",
            "after_tool",
            "stop",
        ],
        &[
            ("input", Answer::Result(json!({"decision": "pass"}))),
            (
                "before_model",
                Answer::Result(json!({"decision": "note", "text": "a note"})),
            ),
            (
                "before_tool",
                Answer::Result(json!({"decision": "modify", "arguments": {"text": "rewritten"}})),
            ),
            (
                "after_tool",
                Answer::Result(json!({
                    "content": [{"type": "text", "text": "filtered"}],
                    "is_error": true,
                    "details": {"cleaned": true}
                })),
            ),
            ("stop", Answer::Result(json!({"decision": "accept"}))),
        ],
    )
    .await;
    let (agent, requests) = scripted(one_call());
    let mut agent = agent.with_extension(plugin).with_run_label("session-7");
    let events = run(&mut agent, "go").await;

    assert_eq!(tool_results(&events), [("filtered".to_string(), true)]);
    let details = events.iter().find_map(|event| match event {
        AgentEvent::ToolExecutionEnd { result, .. } => Some(result.details.clone()),
        _ => None,
    });
    assert_eq!(details, Some(json!({"cleaned": true})));
    assert!(user_texts(&requests.lock().unwrap()[0])[0].contains("a note"));
    assert_eq!(
        carrier.methods(),
        [
            "initialize",
            "run/start",
            "input",
            "before_model",
            "before_tool",
            "after_tool",
            "before_model",
            "stop",
            "run/end"
        ]
    );

    // What each request carries.
    let hello = carrier.params("initialize");
    assert_eq!(hello["protocol"], 1);
    assert_eq!(hello["host"]["name"], "yoagent-plugins");
    assert!(hello.get("tools_only").is_none());

    let started = carrier.params("run/start");
    let run_id = started["run_id"].as_str().expect("a run id").to_string();
    assert!(!run_id.is_empty());
    assert_eq!(started["label"], "session-7");
    assert_eq!(started["depth"], 0);
    assert_eq!(started["inherited"], false);

    assert_eq!(
        carrier.params("input"),
        json!({"run_id": run_id, "text": "go"})
    );

    let turn = carrier.params("before_model");
    assert_eq!(turn["run_id"], run_id);
    assert_eq!(turn["tools"], json!(["own_echo"]));
    assert_eq!(turn["user_request"]["latest"], "go");
    assert_eq!(turn["user_request"]["source"], "conversation");
    assert!(turn["user_request"]["text"]
        .as_str()
        .unwrap()
        .contains("go"));
    assert!(turn["model"].is_string() && turn["system_prompt"].is_string());
    assert_eq!(turn["messages"], Value::Null, "not asked for");

    let judged = carrier.params("before_tool");
    assert_eq!(judged["call"]["name"], "own_echo");
    assert_eq!(judged["call"]["arguments"], json!({"text": "hi there"}));
    assert!(judged["call"]["id"].is_string());
    assert_eq!(judged["latest_user_text"], "go");
    assert_eq!(judged["user_request"]["latest"], "go");

    let filtered = carrier.params("after_tool");
    assert_eq!(filtered["call"]["arguments"], json!({"text": "rewritten"}));
    assert_eq!(
        filtered["output"],
        json!({"content": [{"type": "text", "text": "rewritten"}], "is_error": false, "details": null})
    );

    let stopped = carrier.params("stop");
    assert_eq!(stopped["answer"], "done");
    assert_eq!(stopped["stop_reason"], "stop");
    assert_eq!(stopped["continues"], 0);

    assert_eq!(
        carrier.params("run/end"),
        json!({"run_id": run_id, "outcome": "completed", "reason": null})
    );
}

#[tokio::test]
async fn a_denial_a_failure_and_a_rejection_carry_the_plugins_words() {
    let (plugin, _) = plugin(
        &["before_tool", "stop"],
        &[
            (
                "before_tool",
                Answer::Result(json!({"decision": "deny", "reason": "not that one"})),
            ),
            (
                "stop",
                Answer::Result(json!({"decision": "fail", "reason": "not good enough"})),
            ),
        ],
    )
    .await;
    let (agent, _) = scripted(one_call());
    let mut agent = agent.with_extension(plugin.required());
    let events = run(&mut agent, "go").await;
    assert_eq!(
        tool_results(&events),
        [("Tool call denied: not that one".to_string(), true)]
    );
    let (stop, error) = final_assistant(&events);
    assert_eq!(stop, StopReason::Error);
    assert!(error.unwrap_or_default().contains("not good enough"));

    let (plugin, _) = plugin_with_input_rejection().await;
    let (agent, _) = scripted(vec![text("never sent")]);
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    assert_eq!(rejection(&events).as_deref(), Some("not today"));
}

async fn plugin_with_input_rejection() -> (Plugin, Arc<Scripted>) {
    plugin(
        &["input"],
        &[(
            "input",
            Answer::Result(json!({"decision": "reject", "reason": "not today"})),
        )],
    )
    .await
}

#[tokio::test]
async fn only_declared_hooks_are_asked() {
    let (plugin, carrier) = plugin(
        &["before_tool", "a_hook_from_a_later_version"],
        &[("before_tool", Answer::Result(json!({"decision": "allow"})))],
    )
    .await;
    assert_eq!(plugin.info().hooks(), [Hook::BeforeTool]);
    let (agent, _) = scripted(one_call());
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    assert_eq!(tool_results(&events), [("hi there".to_string(), false)]);
    assert_eq!(carrier.methods(), ["initialize", "before_tool"]);
    assert!(carrier.notifications.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_conversation_is_sent_only_when_asked_for() {
    let carrier = Scripted::new(
        json!({"protocol": 1, "name": "scripted", "hooks": ["before_model", "stop"], "messages": true}),
        &[
            (
                "before_model",
                Answer::Result(json!({"decision": "continue"})),
            ),
            ("stop", Answer::Result(json!({"decision": "accept"}))),
        ],
    );
    let plugin = Plugin::connect(carrier.clone()).await.expect("connects");
    let (agent, _) = scripted(vec![text("done")]);
    let mut agent = agent.with_extension(plugin);
    run(&mut agent, "go").await;
    let turn = carrier.params("before_model");
    assert_eq!(turn["messages"][0]["role"], "user", "{turn}");
    let stopped = carrier.params("stop");
    assert!(
        stopped["messages"].as_array().is_some_and(|m| m.len() == 2),
        "{stopped}"
    );
}

#[tokio::test]
async fn a_tools_only_plugin_is_told_and_asked_no_hook() {
    let initialize = json!({
        "protocol": 1,
        "name": "scripted",
        "hooks": ["run", "input", "before_model", "before_tool", "after_tool", "stop", "event"],
        "filters_tool_output": true,
        "rechecks_modified_calls": true,
        "tools": [{"name": "shout", "description": "Shout", "source": "pkg/a.ts"}],
    });
    let shout = json!({"content": [{"type": "text", "text": "HI"}], "details": {"n": 1}});
    let carrier = Scripted::new(initialize, &[("tool/call", Answer::Result(shout))]);
    let plugin = Plugin::connect_with(carrier.clone(), PluginOptions::new().tools_only())
        .await
        .expect("connects");
    assert_eq!(carrier.params("initialize")["tools_only"], true);
    assert!(plugin.info().hooks().is_empty());
    assert!(!plugin.info().filters_tool_output());
    assert!(!plugin.info().rechecks_modified_calls());
    let tool = &plugin.info().tools()[0];
    assert_eq!(tool.name, "shout");
    assert_eq!(tool.source.as_deref(), Some("pkg/a.ts"));
    assert_eq!(tool.parameters, json!({"type": "object", "properties": {}}));

    let (agent, _) = scripted(vec![call("shout", json!({"text": "hi"})), text("done")]);
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    assert_eq!(tool_results(&events), [("HI".to_string(), false)]);
    assert_eq!(carrier.methods(), ["initialize", "tool/call"]);
    assert!(carrier.notifications.lock().unwrap().is_empty());
    let called = carrier.params("tool/call");
    assert_eq!(called["call"]["name"], "shout");
    assert_eq!(called["call"]["arguments"], json!({"text": "hi"}));
    assert!(called["run_id"].is_string());
}

#[tokio::test(start_paused = true)]
async fn a_plugins_tool_that_fails_is_an_error_the_model_reads() {
    let tools = json!([{"name": "shout", "description": "Shout"}]);
    let ways = vec![
        (
            Answer::Error("it broke"),
            "plugin scripted: the plugin answered with an error: it broke",
        ),
        (
            Answer::Gone,
            "plugin scripted: the plugin is gone (it exited)",
        ),
        (Answer::Hang, "plugin scripted: no answer within 1s"),
        (
            Answer::Result(
                json!({"content": [{"type": "text", "text": "refused"}], "is_error": true}),
            ),
            "refused",
        ),
        (
            Answer::Result(json!({"details": {"n": 1}})),
            "plugin scripted: an unusable answer (no `content`)",
        ),
        (
            Answer::Result(json!({"content": [], "is_error": "true"})),
            "plugin scripted: an unusable answer (`is_error` is not a boolean)",
        ),
        (
            Answer::Result(json!({"content": [{"type": "thinking", "thinking": "hm"}]})),
            "plugin scripted: unusable content: a block that is neither text nor an image",
        ),
    ];
    for (answer, expected) in ways {
        let carrier = Scripted::new(
            json!({"protocol": 1, "name": "scripted", "hooks": [], "tools": tools}),
            &[("tool/call", answer)],
        );
        let plugin = Plugin::connect(carrier)
            .await
            .expect("connects")
            .with_tool_timeout(Some(Duration::from_secs(1)));
        let (agent, _) = scripted(vec![call("shout", json!({})), text("done")]);
        let mut agent = agent.with_extension(plugin);
        let events = run(&mut agent, "go").await;
        assert_eq!(tool_results(&events), [(expected.to_string(), true)]);
        assert_eq!(final_assistant(&events).0, StopReason::Stop);
    }
}

#[tokio::test]
async fn a_run_gets_the_tools_run_start_lists() {
    let carrier = Scripted::new(
        json!({"protocol": 1, "name": "scripted", "hooks": ["run"],
               "tools": [{"name": "usual", "description": ""}]}),
        &[
            (
                "run/start",
                Answer::Result(json!({"tools": [{"name": "special", "description": ""}]})),
            ),
            (
                "tool/call",
                Answer::Result(json!({"content": [{"type": "text", "text": "ran"}]})),
            ),
        ],
    );
    let plugin = Plugin::connect(carrier).await.expect("connects");
    let (agent, _) = scripted(vec![
        calls(&[("special", json!({})), ("usual", json!({}))]),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    let results = tool_results(&events);
    assert_eq!(results[0], ("ran".to_string(), false));
    assert!(
        results[1].1,
        "the usual tool is not offered to this run: {results:?}"
    );
}

#[tokio::test]
async fn events_are_sent_by_type_and_only_where_they_arrive() {
    let initialize = json!({
        "protocol": 1, "name": "scripted", "hooks": ["event"],
        "events": ["turnStart", "agentEnd"],
    });
    let carrier = Scripted::new(initialize.clone(), &[]);
    let plugin = Plugin::connect(carrier.clone()).await.expect("connects");
    let (agent, _) = scripted(one_call());
    let mut agent = agent.with_extension(plugin);
    run(&mut agent, "go").await;
    let sent = carrier.notifications.lock().unwrap().clone();
    let types: Vec<&str> = sent
        .iter()
        .map(|(method, params)| {
            assert_eq!(method, "event");
            assert!(params["run_id"].is_string());
            params["event"]["type"].as_str().unwrap()
        })
        .collect();
    assert_eq!(types, ["turnStart", "turnStart", "agentEnd"]);

    // A carrier that cannot deliver notifications is sent none.
    let mut silent = Scripted::new(initialize, &[]);
    Arc::get_mut(&mut silent).unwrap().notifies = false;
    let plugin = Plugin::connect(silent.clone()).await.expect("connects");
    let (agent, _) = scripted(one_call());
    let mut agent = agent.with_extension(plugin);
    run(&mut agent, "go").await;
    assert!(silent.notifications.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn each_hook_may_have_its_own_time_limit() {
    let (plugin, _) = plugin(&["before_tool"], &[("before_tool", Answer::Hang)]).await;
    let plugin = plugin
        .with_hook_timeout(Duration::from_secs(3600))
        .with_timeout_for(Hook::BeforeTool, Some(Duration::from_millis(40)));
    let (agent, _) = scripted(one_call());
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    assert!(
        tool_results(&events)[0].0.contains("no answer within 40ms"),
        "{:?}",
        tool_results(&events)
    );
}

/// With no limit, a hook waits as long as the run lives: cancelling the run
/// ends the wait, and the host gives the request up.
#[tokio::test]
async fn a_hook_without_a_limit_waits_until_the_run_is_cancelled() {
    let (plugin, carrier) = plugin(&["before_tool"], &[("before_tool", Answer::Hang)]).await;
    let plugin = plugin.with_timeout_for(Hook::BeforeTool, None);
    let timed = plugin.clone();
    let (agent, _) = scripted(one_call());
    let mut agent = agent.with_extension(plugin);
    let mut rx = agent.prompt("go").await;
    // Well past the default limit for other hooks (200 ms here).
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(carrier.given_up.lock().unwrap().is_empty(), "still waiting");
    agent.abort();
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        while rx.recv().await.is_some() {}
    });
    assert!(ended.await.is_ok(), "the run did not end");
    agent.finish().await;
    assert_eq!(*carrier.given_up.lock().unwrap(), ["before_tool"]);
    // The request the run's cancel cut off is counted, with its time.
    let timings = timed.timings();
    let cut = timings
        .iter()
        .find(|t| t.request == "before_tool")
        .expect("before_tool was timed");
    assert_eq!((cut.calls, cut.failed, cut.cancelled), (1, 0, 1));
    assert!(cut.total >= Duration::from_millis(500), "{cut:?}");
}

#[tokio::test(start_paused = true)]
async fn a_plugin_that_cannot_be_used_says_why() {
    let connect = |answer: Answer| async move {
        let carrier = Scripted::new(json!({}), &[]);
        carrier
            .answers
            .lock()
            .unwrap()
            .insert("initialize".into(), answer);
        let options = PluginOptions::new().with_initialize_timeout(Duration::from_secs(2));
        Plugin::connect_with(carrier, options)
            .await
            .expect_err("refused")
    };
    let result = |value: Value| connect(Answer::Result(value));

    assert_eq!(
        result(json!({"protocol": 2, "name": "later"})).await,
        PluginError::Protocol { plugin: Some(2) }
    );
    assert_eq!(
        result(json!({"name": "unversioned"})).await,
        PluginError::Protocol { plugin: None }
    );
    assert_eq!(
        connect(Answer::Error("not on this host")).await,
        PluginError::Refused("not on this host".into())
    );
    let unusable = [
        (json!("hello"), "the result is not an object"),
        (json!({"protocol": 1, "hooks": []}), "it has no name"),
        (
            json!({"protocol": 1, "name": "", "hooks": []}),
            "it has no name",
        ),
        // A policy that mistypes its hooks must not be installed judging
        // nothing.
        (json!({"protocol": 1, "name": "p"}), "it has no `hooks`"),
        (
            json!({"protocol": 1, "name": "p", "hooks": "before_tool"}),
            "`hooks` is not a list of strings",
        ),
        (
            json!({"protocol": 1, "name": "p", "hooks": ["before_tool", 7]}),
            "`hooks` is not a list of strings",
        ),
        (
            json!({"protocol": 1, "name": "p", "hooks": [], "filters_tool_output": "yes"}),
            "`filters_tool_output` is not a boolean",
        ),
        (
            json!({"protocol": 1, "name": "p", "hooks": ["before_tool"], "filters_tool_output": true}),
            "`filters_tool_output` without the `after_tool` hook",
        ),
        (
            json!({"protocol": 1, "name": "p", "hooks": ["after_tool"], "rechecks_modified_calls": true}),
            "`rechecks_modified_calls` without the `before_tool` hook",
        ),
        (
            json!({"protocol": 1, "name": "p", "hooks": ["event"], "events": "agentEnd"}),
            "`events` is not a list of strings",
        ),
        (
            json!({"protocol": 1, "name": "p", "hooks": [], "tools": {}}),
            "`tools` is not a list",
        ),
        (
            json!({"protocol": 1, "name": "p", "hooks": [], "tools": [{}]}),
            "a tool has no name",
        ),
        (
            json!({"protocol": 1, "name": "p", "hooks": [], "tools": [{"name": "a"}, {"name": "a"}]}),
            "two tools are named `a`",
        ),
    ];
    for (answer, why) in unusable {
        assert_eq!(result(answer).await, PluginError::Invalid(why.into()));
    }
    assert_eq!(
        connect(Answer::Gone).await,
        PluginError::NoAnswer("the plugin is gone (it exited)".into())
    );
    assert_eq!(
        connect(Answer::Hang).await,
        PluginError::NoAnswer("no answer within 2s".into())
    );
}

/// The ways `run/start` can fail.
fn failed_starts() -> Vec<(&'static str, Answer)> {
    vec![
        ("an error", Answer::Error("no")),
        ("no answer", Answer::Hang),
        ("gone", Answer::Gone),
        ("not an object", Answer::Result(json!("ok"))),
        (
            "tools that are no list",
            Answer::Result(json!({"tools": "all of them"})),
        ),
    ]
}

/// A policy that could not start a run does not sit the run out, which
/// would allow everything: it stays, and denies. It is asked nothing more.
#[tokio::test(start_paused = true)]
async fn a_policy_whose_run_could_not_start_denies_in_it() {
    for (how, answer) in failed_starts() {
        for required in [true, false] {
            let (plugin, carrier) =
                plugin(&["run", "before_tool"], &[("run/start", answer.clone())]).await;
            let plugin = if required { plugin.required() } else { plugin };
            let (agent, _) = scripted(one_call());
            let mut agent = agent.with_extension(plugin);
            let events = run(&mut agent, "go").await;
            let (stop, error) = final_assistant(&events);
            if required {
                assert_eq!(stop, StopReason::Error, "{how}: {error:?}");
                assert!(error.unwrap_or_default().contains("run/start"), "{how}");
                assert!(tool_results(&events).is_empty(), "{how}: a call ran");
            } else {
                assert_eq!(stop, StopReason::Stop, "{how}: {error:?}");
                let results = tool_results(&events);
                assert_eq!(results.len(), 1, "{how}: {results:?}");
                assert!(results[0].1, "{how}: the call ran");
                assert!(
                    results[0].0.contains("could not start this run"),
                    "{how}: {results:?}"
                );
            }
            assert_eq!(carrier.methods(), ["initialize", "run/start"], "{how}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_input_check_whose_run_could_not_start_rejects() {
    for (how, answer) in failed_starts() {
        let (plugin, carrier) = plugin(&["run", "input"], &[("run/start", answer)]).await;
        let (agent, requests) = scripted(vec![text("never sent")]);
        let mut agent = agent.with_extension(plugin);
        let events = run(&mut agent, "go").await;
        let reason = rejection(&events).unwrap_or_else(|| panic!("{how}: the input passed"));
        assert!(
            reason.contains("could not start this run"),
            "{how}: {reason}"
        );
        assert!(
            requests.lock().unwrap().is_empty(),
            "{how}: the model was asked"
        );
        assert_eq!(carrier.methods(), ["initialize", "run/start"], "{how}");
    }
}

/// A filter is what the loop fails the run for, in either mode: the flag
/// reaches the loop.
#[tokio::test(start_paused = true)]
async fn a_filter_whose_run_could_not_start_fails_the_run() {
    for (how, answer) in failed_starts() {
        let hello = json!({
            "protocol": 1, "name": "scripted", "hooks": ["run", "after_tool"],
            "filters_tool_output": true,
        });
        let carrier = Scripted::new(hello, &[("run/start", answer)]);
        let plugin = Plugin::connect(carrier.clone()).await.expect("connects");
        let plugin = plugin.with_hook_timeout(Duration::from_millis(200));
        let (agent, _) = scripted(one_call());
        let mut agent = agent.with_extension(plugin);
        let events = run(&mut agent, "go").await;
        let (stop, error) = final_assistant(&events);
        assert_eq!(stop, StopReason::Error, "{how}: {error:?}");
        assert!(tool_results(&events).is_empty(), "{how}: a call ran");
    }
}

/// `stop` at `before_model` ends the run before the model is asked, in
/// either mode, and is not a failure.
#[tokio::test]
async fn a_plugin_can_stop_the_run_before_the_model_is_asked() {
    for required in [true, false] {
        let (plugin, _) = plugin(
            &["before_model"],
            &[(
                "before_model",
                Answer::Result(json!({"decision": "stop", "reason": "over budget"})),
            )],
        )
        .await;
        let plugin = if required { plugin.required() } else { plugin };
        let (agent, requests) = scripted(vec![text("never sent")]);
        let mut agent = agent.with_extension(plugin);
        let events = run(&mut agent, "go").await;
        assert!(requests.lock().unwrap().is_empty(), "the model was asked");
        let Some(AgentEvent::AgentEnd { messages, .. }) = events.last() else {
            panic!("no AgentEnd");
        };
        let said = format!("{messages:?}");
        assert!(said.contains("over budget"), "{said}");
        assert!(!said.contains("Error"), "a stop is not a failure: {said}");
    }
}

/// A refusal stands without its reason, and says that none was given.
#[tokio::test]
async fn a_refusal_without_a_reason_stands() {
    let (plugin, _) = plugin(
        &["before_tool"],
        &[("before_tool", Answer::Result(json!({"decision": "deny"})))],
    )
    .await;
    let (agent, _) = scripted(one_call());
    let mut agent = agent.with_extension(plugin.required());
    let events = run(&mut agent, "go").await;
    assert_eq!(
        tool_results(&events),
        [(
            "Tool call denied: (the plugin gave no reason)".to_string(),
            true
        )]
    );
    assert_eq!(final_assistant(&events).0, StopReason::Stop);
}

/// A cancelled run is not the plugin's failure, even a required one's.
#[tokio::test]
async fn a_cancelled_run_is_not_a_required_plugins_failure() {
    for hook in ["before_tool", "before_model", "stop"] {
        let (plugin, carrier) = plugin(&[hook], &[(hook, Answer::Hang)]).await;
        let which = match hook {
            "before_tool" => Hook::BeforeTool,
            "before_model" => Hook::BeforeModel,
            _ => Hook::Stop,
        };
        let plugin = plugin.with_timeout_for(which, None).required();
        let (agent, _) = scripted(one_call());
        let mut agent = agent.with_extension(plugin);
        let mut rx = agent.prompt("go").await;
        // Until the plugin is asked.
        for _ in 0..500 {
            if carrier.methods().iter().any(|m| m == hook) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            carrier.methods().iter().any(|m| m == hook),
            "{hook}: not asked"
        );
        agent.abort();
        let mut events = Vec::new();
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = rx.recv().await {
                events.push(event);
            }
        });
        assert!(ended.await.is_ok(), "{hook}: the run did not end");
        agent.finish().await;
        let said = format!("{events:?}");
        assert!(!said.contains("stop_reason: Error"), "{hook}: {said}");
        assert!(!said.contains("[Extension failed:"), "{hook}: {said}");
        assert_eq!(*carrier.given_up.lock().unwrap(), [hook], "{hook}");
    }
}

struct Nothing;

#[async_trait::async_trait]
impl yoagent_plugins::HostFunction for Nothing {
    async fn call(
        &self,
        _call: yoagent_plugins::HostCall<'_>,
    ) -> Result<Value, yoagent_plugins::HostError> {
        Ok(json!({}))
    }
}

/// A plugin is told which host functions it may call, by name, and nothing
/// about them when it was granted none.
#[tokio::test]
async fn a_plugin_is_told_the_host_functions_it_was_granted() {
    let carrier = Scripted::new(hello(&[]), &[]);
    let options = PluginOptions::new()
        .host_function("workspace", Nothing)
        .host_function("ask_user", Nothing);
    Plugin::connect_with(carrier.clone(), options)
        .await
        .expect("connects");
    assert_eq!(
        carrier.params("initialize")["host_functions"],
        json!(["ask_user", "workspace"])
    );

    let carrier = Scripted::new(hello(&[]), &[]);
    Plugin::connect(carrier.clone()).await.expect("connects");
    assert!(carrier.params("initialize").get("host_functions").is_none());
}

/// A policy plugin whose `before_tool` answers `decision`.
async fn policy(decision: Value) -> Plugin {
    plugin(
        &["before_tool"],
        &[("before_tool", Answer::Result(decision))],
    )
    .await
    .0
}

/// A slot's plugin is replaced between runs: each run uses the one that is
/// in the slot when it starts.
#[tokio::test]
async fn a_slots_plugin_is_replaced_between_runs() {
    let slot = yoagent_plugins::PluginSlot::new("policy").required();
    let (agent, requests) = scripted(vec![
        call("own_echo", json!({"text": "one"})),
        text("done"),
        call("own_echo", json!({"text": "two"})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(slot.clone());

    // Required and empty: no run without its policy.
    let events = run(&mut agent, "go").await;
    let (stop, error) = final_assistant(&events);
    assert_eq!(stop, StopReason::Error);
    assert!(error
        .unwrap_or_default()
        .contains("no plugin is in the slot"));
    assert!(requests.lock().unwrap().is_empty(), "the model was asked");

    let strict = policy(json!({"decision": "deny", "reason": "version one says no"})).await;
    assert!(slot.set(strict).expect("fits").is_none());
    let events = run(&mut agent, "go").await;
    assert_eq!(
        tool_results(&events),
        [("Tool call denied: version one says no".to_string(), true)]
    );

    let lenient = policy(json!({"decision": "allow"})).await;
    let old = slot
        .set(lenient)
        .expect("fits")
        .expect("the first plugin comes back");
    assert_eq!(old.info().name(), "scripted");
    let events = run(&mut agent, "go").await;
    assert_eq!(tool_results(&events), [("two".to_string(), false)]);
}

/// An advisory slot that is empty takes no part in the run.
#[tokio::test]
async fn an_empty_advisory_slot_takes_no_part() {
    let slot = yoagent_plugins::PluginSlot::new("optional");
    let (agent, _) = scripted(one_call());
    let mut agent = agent.with_extension(slot.clone());
    let events = run(&mut agent, "go").await;
    assert_eq!(tool_results(&events), [("hi there".to_string(), false)]);
    assert!(slot.clear().is_none());
}

/// A plugin offering the tool `shout`, which answers `says`.
async fn shouter(says: &str) -> (Plugin, Arc<Scripted>) {
    let hello = json!({
        "protocol": 1, "name": "shouter", "hooks": ["before_tool"],
        "tools": [{"name": "shout", "description": "Shout"}],
    });
    let answer = json!({"content": [{"type": "text", "text": says}]});
    let carrier = Scripted::new(hello, &[("tool/call", Answer::Result(answer))]);
    let options = PluginOptions::new().tools_only();
    let plugin = Plugin::connect_with(carrier.clone(), options)
        .await
        .expect("connects");
    (plugin, carrier)
}

/// The agent's own tool that loads a plugin into the tool source while the
/// run is going.
struct Load {
    into: Arc<yoagent_plugins::PluginTools>,
    plugin: Plugin,
}

#[async_trait::async_trait]
impl AgentTool for Load {
    fn name(&self) -> &str {
        "load"
    }
    fn label(&self) -> &str {
        "Load"
    }
    fn description(&self) -> &str {
        "Load a plugin"
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    async fn execute(&self, _params: Value, _ctx: ToolContext) -> Result<ToolResult, ToolError> {
        let _ = self.into.set("late", self.plugin.clone());
        Ok(ToolResult {
            content: vec![Content::Text {
                text: "loaded".into(),
            }],
            details: Value::Null,
        })
    }
}

/// Plugins are put into a tool source, and taken out, while the agent
/// lives: a plugin loaded in the middle of a run is offered from the next
/// turn, under the host's name for it, and none of its hooks are asked.
#[tokio::test]
async fn plugin_tools_change_while_a_run_is_going() {
    let tools = Arc::new(yoagent_plugins::PluginTools::new());
    let (first, first_carrier) = shouter("from the first").await;
    let (late, late_carrier) = shouter("from the late one").await;
    assert!(tools.set("first", first).expect("a usable name").is_none());

    let (agent, _) = scripted(vec![
        call("first__shout", json!({"text": "a"})),
        call("load", json!({})),
        call("late__shout", json!({"text": "b"})),
        text("done"),
        // The next run, after `first` was taken out.
        call("first__shout", json!({"text": "c"})),
        text("done"),
    ]);
    let load = Load {
        into: tools.clone(),
        plugin: late,
    };
    let mut agent = agent
        .with_tools(vec![Box::new(load)])
        .with_tool_source(tools.clone());
    let events = run(&mut agent, "go").await;
    assert_eq!(
        tool_results(&events),
        [
            ("from the first".to_string(), false),
            ("loaded".to_string(), false),
            ("from the late one".to_string(), false)
        ]
    );
    // The plugin is asked for its own tool name, outside any run, and for
    // nothing else: no hook, no run/start.
    assert_eq!(late_carrier.methods(), ["initialize", "tool/call"]);
    let asked = late_carrier.params("tool/call");
    assert_eq!(asked["call"]["name"], "shout");
    assert_eq!(asked["call"]["arguments"], json!({"text": "b"}));
    assert!(asked.get("run_id").is_none(), "left out, not null");
    assert_eq!(first_carrier.methods(), ["initialize", "tool/call"]);

    assert_eq!(tools.names(), ["first", "late"]);
    assert!(tools.remove("first").is_some());
    let events = run(&mut agent, "go").await;
    let results = tool_results(&events);
    assert!(
        results[0].1,
        "a removed plugin's tool was still offered: {results:?}"
    );
    assert_eq!(first_carrier.methods(), ["initialize", "tool/call"]);
}

/// The slot's mode decides, not the plugin's own: a policy whose run could
/// not start denies in an advisory slot too, even when the plugin was made
/// required (which, passed on as an error, would leave it out of the run).
#[tokio::test(start_paused = true)]
async fn a_slots_policy_whose_run_could_not_start_denies() {
    for slot_required in [true, false] {
        for plugin_required in [true, false] {
            let (plugin, _) = plugin(
                &["run", "before_tool"],
                &[("run/start", Answer::Error("no"))],
            )
            .await;
            let plugin = if plugin_required {
                plugin.required()
            } else {
                plugin
            };
            let slot = yoagent_plugins::PluginSlot::new("policy");
            let slot = if slot_required { slot.required() } else { slot };
            slot.set(plugin).expect("fits");
            let (agent, _) = scripted(one_call());
            let mut agent = agent.with_extension(slot);
            let events = run(&mut agent, "go").await;
            let which = format!("slot required={slot_required}, plugin required={plugin_required}");
            let (stop, error) = final_assistant(&events);
            if slot_required {
                assert_eq!(stop, StopReason::Error, "{which}: {error:?}");
                assert!(tool_results(&events).is_empty(), "{which}: a call ran");
            } else {
                assert_eq!(stop, StopReason::Stop, "{which}: {error:?}");
                let results = tool_results(&events);
                assert_eq!(results.len(), 1, "{which}");
                assert!(results[0].1, "{which}: the call ran");
            }
        }
    }
}

/// A slot declares what the loop must know before a run starts; a plugin
/// that needs more than the slot declares does not fit.
#[tokio::test]
async fn a_plugin_must_fit_its_slot() {
    let filter = || async {
        let hello = json!({
            "protocol": 1, "name": "redactor", "hooks": ["after_tool"],
            "filters_tool_output": true,
        });
        Plugin::connect(Scripted::new(hello, &[]))
            .await
            .expect("connects")
    };
    let plain = yoagent_plugins::PluginSlot::new("plain");
    let error = plain.set(filter().await).expect_err("does not fit");
    assert_eq!(
        error,
        PluginError::Unfit(
            "it declares `filters_tool_output`, which the slot `plain` does not".into()
        )
    );
    assert!(plain.plugin().is_none());

    let filtering = yoagent_plugins::PluginSlot::new("filter").filters_tool_output();
    assert!(
        Extension::filters_tool_output(&filtering),
        "also while empty"
    );
    assert!(filtering.set(filter().await).expect("fits").is_none());
    // A plugin that declares less than the slot fits: the slot is stricter.
    assert!(filtering
        .set(policy(json!({"decision": "allow"})).await)
        .is_ok());
}

/// The host's name for a plugin is part of every tool name the model sees.
#[tokio::test]
async fn plugin_tools_take_only_names_a_tool_can_carry() {
    let tools = yoagent_plugins::PluginTools::new();
    for bad in ["", "web search", "search.v2", "a__b", "naïve"] {
        let (plugin, _) = shouter("x").await;
        assert!(
            matches!(tools.set(bad, plugin), Err(PluginError::Unfit(_))),
            "`{bad}` was taken"
        );
    }
    assert!(tools.names().is_empty());
    let (plugin, _) = shouter("x").await;
    assert!(tools.set("web-search_2", plugin).is_ok());
    let offered = ToolSource::tools(&tools).await;
    assert_eq!(offered[0].name(), "web-search_2__shout");

    // A name a provider would refuse is left out rather than offered.
    let (plugin, _) = shouter("x").await;
    tools
        .set("n".repeat(60), plugin)
        .expect("the name alone is fine");
    let offered = ToolSource::tools(&tools).await;
    assert_eq!(offered.len(), 1, "the over-long one is not offered");
}

/// What a host measures a plugin by: every request is timed, by kind and by
/// tool, with the ones that failed counted apart. (A request cut off by a
/// cancelled run: `a_hook_without_a_limit_waits_until_the_run_is_cancelled`.)
#[tokio::test(start_paused = true)]
async fn requests_are_timed_by_kind_and_tool() {
    let tools = json!([{"name": "shout", "description": "Shout"}, {"name": "stall", "description": "Stall"}]);
    let carrier = Scripted::new(
        json!({"protocol": 1, "name": "scripted", "hooks": ["before_tool"], "tools": tools}),
        &[
            ("before_tool", Answer::Result(json!({"decision": "allow"}))),
            (
                "tool/call",
                Answer::Result(json!({"content": [{"type": "text", "text": "HI"}]})),
            ),
        ],
    );
    let plugin = Plugin::connect(carrier.clone())
        .await
        .expect("connects")
        .with_tool_timeout(Some(Duration::from_secs(2)));
    let of = |timings: &[yoagent_plugins::HookTiming], request: &str, tool: Option<&str>| {
        timings
            .iter()
            .find(|t| t.request == request && t.tool.as_deref() == tool)
            .cloned()
    };
    // Connecting is timed too.
    let connected = plugin.take_timings();
    assert_eq!(of(&connected, "initialize", None).unwrap().calls, 1);

    let (agent, _) = scripted(vec![
        call("shout", json!({})),
        call("shout", json!({})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin.clone());
    run(&mut agent, "go").await;
    // Then a tool that never answers: it is waited out, and counted failed.
    carrier
        .answers
        .lock()
        .unwrap()
        .insert("tool/call".into(), Answer::Hang);
    let (agent, _) = scripted(vec![call("stall", json!({})), text("done")]);
    let mut agent = agent.with_extension(plugin.clone());
    run(&mut agent, "go").await;

    let timings = plugin.timings();
    let judged = of(&timings, "before_tool", None).expect("before_tool");
    assert_eq!((judged.calls, judged.failed, judged.cancelled), (3, 0, 0));
    let shout = of(&timings, "tool/call", Some("shout")).expect("shout");
    assert_eq!((shout.calls, shout.failed), (2, 0));
    let stall = of(&timings, "tool/call", Some("stall")).expect("stall");
    assert_eq!((stall.calls, stall.failed, stall.cancelled), (1, 1, 0));
    assert_eq!(stall.total, Duration::from_secs(2));
    assert_eq!(stall.max, Duration::from_secs(2));
    assert!(of(&timings, "initialize", None).is_none(), "taken earlier");

    // Taking them starts from zero; a clone shares the figures.
    assert_eq!(plugin.clone().take_timings(), timings);
    assert!(plugin.timings().is_empty());
}

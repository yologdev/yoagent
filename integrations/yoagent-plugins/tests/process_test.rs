//! Plugins in Node and Python on the child-process carrier, run through a
//! real agent loop with a scripted model. Needs `node` and `python3`.

mod common;

use std::time::Duration;

use common::*;
use serde_json::json;
use yoagent::*;
use yoagent_plugins::{
    Hook, HostCall, HostError, HostFunction, Plugin, PluginError, PluginOptions,
};

const RUNTIMES: [&str; 2] = ["node", "python3"];

async fn conformance(runtime: &str) -> Plugin {
    Plugin::spawn(conformance_plugin(runtime))
        .await
        .expect("the plugin starts")
}

/// A plugin written as a few lines of Node, for the ways one can misbehave.
fn node_script(script: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("node");
    command.args(["-e", script]);
    command
}

/// Answers `initialize` as a policy named `broken`, then runs `then` for
/// every other request `m`.
fn broken(then: &str) -> tokio::process::Command {
    node_script(&format!(
        r#"
        const say = (m) => console.log(JSON.stringify({{jsonrpc: "2.0", ...m}}));
        require("readline").createInterface({{input: process.stdin}}).on("line", (line) => {{
            const m = JSON.parse(line);
            if (m.method === "initialize") {{
                say({{id: m.id, result: {{protocol: 1, name: "broken", hooks: ["before_tool"]}}}});
            }} else if (m.id !== undefined) {{
                {then}
            }}
        }});
        "#
    ))
}

/// What a plugin says about itself is readable without a run: the probe a
/// host needs to vet one.
#[tokio::test]
async fn a_plugin_says_what_it_is() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let plugin = conformance(runtime).await;
        let info = plugin.info();
        assert_eq!(info.name(), "conformance");
        assert_eq!(info.version(), Some("1.0.0"));
        assert_eq!(
            info.hooks(),
            [
                Hook::Run,
                Hook::Input,
                Hook::BeforeModel,
                Hook::BeforeTool,
                Hook::AfterTool,
                Hook::Stop,
                Hook::Event
            ]
        );
        assert!(info.filters_tool_output());
        let tools: Vec<&str> = info.tools().iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            tools,
            ["echo", "fail", "refuse", "wait", "ask_host", "seen"],
            "{runtime}"
        );
        assert!(plugin.exited().is_none());
    }
}

/// A plugin's tools, its policy (allow, rewrite, deny) over the agent's own
/// tool, and its output filter.
#[tokio::test]
async fn a_plugin_offers_tools_and_judges_and_filters_calls() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let (agent, _) = scripted(vec![
            call("echo", json!({"text": "hello"})),
            call("own_echo", json!({"text": "kept", "rewrite": true})),
            call("own_echo", json!({"text": "never run", "deny": true})),
            call("own_echo", json!({"text": "the secret is out"})),
            call("refuse", json!({})),
            call("fail", json!({})),
            text("done"),
        ]);
        let mut agent = agent.with_extension(conformance(runtime).await);
        let events = run(&mut agent, "go").await;
        let results = tool_results(&events);
        assert_eq!(
            results[..5],
            [
                ("hello".to_string(), false),
                // The rewritten arguments have no `text`.
                ("(no text)".to_string(), false),
                ("Tool call denied: denied".to_string(), true),
                ("the [redacted] is out".to_string(), false),
                ("refused".to_string(), true),
            ],
            "{runtime}"
        );
        assert!(results[5].1, "{runtime}: {results:?}");
        assert!(
            results[5].0.contains("this tool always fails"),
            "{runtime}: {results:?}"
        );
        assert_eq!(final_assistant(&events).0, StopReason::Stop, "{runtime}");
    }
}

/// The other hooks: a turn note, an input check, a verifier, events, and
/// the runs' starts and ends.
#[tokio::test]
async fn a_plugin_notes_checks_input_and_verifies() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let plugin = conformance(runtime).await;

        // The note reaches the request, not the history; the verifier sends
        // the run round once.
        let (agent, requests) = scripted(vec![text("unfinished"), text("all of it")]);
        let mut agent = agent.with_extension(plugin.clone());
        let events = run(&mut agent, "explain").await;
        let requests = requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2, "{runtime}: one more turn was asked for");
        assert!(
            user_texts(&requests[0])[0].contains("model:"),
            "{runtime}: {:?}",
            user_texts(&requests[0])
        );
        assert!(
            user_texts(&requests[1])
                .iter()
                .any(|t| t.contains("finish")),
            "{runtime}: {:?}",
            user_texts(&requests[1])
        );
        // (`model:` with no space after it: the note, not a debug field.)
        let history = format!("{:?}", agent.messages());
        assert!(
            !history
                .split("model:")
                .skip(1)
                .any(|rest| !rest.starts_with(' ')),
            "{runtime}: the note was stored"
        );
        assert_eq!(final_assistant(&events).0, StopReason::Stop);

        // A rejected input starts no model request.
        let (agent, requests) = scripted(vec![text("never sent")]);
        let mut agent = agent.with_extension(plugin.clone());
        let events = run(&mut agent, "please reject this").await;
        assert!(requests.lock().unwrap().is_empty(), "{runtime}");
        assert_eq!(rejection(&events).as_deref(), Some("rejected"), "{runtime}");

        // The plugin saw events, and the earlier runs' starts and ends.
        let (agent, _) = scripted(vec![call("seen", json!({})), text("ok")]);
        let mut agent = agent.with_extension(plugin);
        let events = run(&mut agent, "what did you see").await;
        let seen: serde_json::Value = serde_json::from_str(&tool_results(&events)[0].0).unwrap();
        assert_eq!(seen["runs_started"], 3, "{runtime}: {seen}");
        assert_eq!(seen["runs_ended"], 2, "{runtime}: {seen}");
        assert!(seen["events"].as_u64().unwrap() > 5, "{runtime}: {seen}");
    }
}

/// A run labelled `tools` is offered the tools the plugin lists for it, in
/// place of its usual ones.
#[tokio::test]
async fn a_run_may_get_its_own_tools() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let (agent, _) = scripted(vec![
            call("per_run", json!({})),
            call("echo", json!({"text": "not offered to this run"})),
            text("done"),
        ]);
        let mut agent = agent
            .with_extension(conformance(runtime).await)
            .with_run_label("tools");
        let events = run(&mut agent, "go").await;
        let results = tool_results(&events);
        assert_eq!(results[0], ("per run".to_string(), false), "{runtime}");
        assert!(results[1].1, "{runtime}: {results:?}");
    }
}

/// Parallel calls of one response overlap in the plugin, and cancelling the
/// run cancels the call inside it.
#[tokio::test]
async fn a_cancelled_run_cancels_the_plugins_tool() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let plugin = conformance(runtime).await;
        let (agent, _) = scripted(vec![call("wait", json!({})), text("done")]);
        let mut agent = agent.with_extension(plugin.clone());
        let mut rx = agent.prompt("go").await;
        while let Some(event) = rx.recv().await {
            if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
                break;
            }
        }
        agent.abort();
        let finished = tokio::time::timeout(Duration::from_secs(10), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(finished.is_ok(), "{runtime}: the run did not end");
        agent.finish().await;
        assert!(plugin.exited().is_none(), "{runtime}: the plugin lives on");

        // The plugin counted the cancel: `seen` waits until it has.
        let (agent, _) = scripted(vec![
            call("seen", json!({"wait_for_cancelled": 1})),
            text("ok"),
        ]);
        let mut agent = agent.with_extension(plugin);
        let events = run(&mut agent, "go").await;
        let seen: serde_json::Value = serde_json::from_str(&tool_results(&events)[0].0).unwrap();
        assert_eq!(seen["cancelled"], 1, "{runtime}");
    }
}

/// A tools-only plugin is told so, offers its tools, and none of its hooks
/// is asked: the call it would deny runs.
#[tokio::test]
async fn a_tools_only_plugin_judges_nothing() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let plugin = Plugin::spawn_with(
            conformance_plugin(runtime),
            PluginOptions::new().tools_only(),
        )
        .await
        .expect("the plugin starts");
        assert!(plugin.info().hooks().is_empty());
        assert!(!plugin.info().filters_tool_output());
        let (agent, _) = scripted(vec![
            call("echo", json!({"text": "hello"})),
            call("own_echo", json!({"text": "the secret", "deny": true})),
            text("unfinished"),
        ]);
        let mut agent = agent.with_extension(plugin);
        let events = run(&mut agent, "please reject this").await;
        assert_eq!(rejection(&events), None, "{runtime}");
        assert_eq!(
            tool_results(&events),
            [
                ("hello".to_string(), false),
                ("the secret".to_string(), false)
            ],
            "{runtime}"
        );
    }
}

/// A policy process that cannot answer denies the call. Required: the run
/// fails. Advisory: the call is still denied and the run goes on.
#[tokio::test]
async fn a_policy_process_that_cannot_answer_denies() {
    if !have("node") {
        return;
    }
    let ways = [
        ("exits", "process.exit(3);"),
        (
            "answers an error",
            r#"say({id: m.id, error: {code: -32000, message: "no"}});"#,
        ),
        (
            "prints something else",
            r#"console.log("not the protocol");"#,
        ),
        (
            "answers nonsense",
            r#"say({id: m.id, result: {decision: "perhaps"}});"#,
        ),
        ("answers no object", r#"say({id: m.id, result: "allow"});"#),
        ("hangs", ""),
    ];
    for (how, then) in ways {
        for required in [true, false] {
            let plugin = Plugin::spawn(broken(then))
                .await
                .expect("the plugin starts")
                .with_hook_timeout(Duration::from_millis(500));
            let plugin = if required { plugin.required() } else { plugin };
            let (agent, _) = scripted(vec![call("own_echo", json!({"text": "hi"})), text("done")]);
            let mut agent = agent.with_extension(plugin.clone());
            let events = run(&mut agent, "go").await;
            let results = tool_results(&events);
            assert_eq!(results.len(), 1, "{how} required={required}: {results:?}");
            assert!(results[0].1, "{how} required={required}: the call ran");
            assert!(
                results[0].0.contains("could not judge this call"),
                "{how} required={required}: {results:?}"
            );
            let (stop, error) = final_assistant(&events);
            if required {
                assert_eq!(stop, StopReason::Error, "{how}: {error:?}");
                assert!(
                    error.as_deref().unwrap_or_default().contains("before_tool"),
                    "{how}: {error:?}"
                );
            } else {
                assert_eq!(stop, StopReason::Stop, "{how}: {error:?}");
            }
            if how == "exits" {
                assert!(plugin.exited().is_some(), "an exited plugin says so");
            }
        }
    }
}

/// Output that is not UTF-8, on either stream, neither ends the plugin nor
/// stops the host reading: the lines after it are read as usual.
#[tokio::test]
async fn output_that_is_not_utf8_does_not_end_the_plugin() {
    if !have("node") {
        return;
    }
    let script = r#"
        const say = (m) => console.log(JSON.stringify({jsonrpc: "2.0", ...m}));
        const junk = Buffer.from([0xff, 0xfe, 0x0a]);
        process.stderr.write(junk);
        // More than a pipe holds: a host that stopped reading standard
        // error at the bad bytes would leave this plugin blocked.
        require("fs").writeSync(2, Buffer.alloc(1 << 20, 0x2e));
        process.stderr.write("\n");
        require("readline").createInterface({input: process.stdin}).on("line", (line) => {
            const m = JSON.parse(line);
            process.stderr.write(junk);
            process.stderr.write("judging\n");
            process.stdout.write(junk);
            if (m.method === "initialize") say({id: m.id, result: {protocol: 1, name: "noisy", hooks: ["before_tool"]}});
            else say({id: m.id, result: {decision: "deny", reason: "judged"}});
        });
    "#;
    let plugin = Plugin::spawn(node_script(script)).await.expect("starts");
    let (agent, _) = scripted(vec![
        call("own_echo", json!({"text": "one"})),
        call("own_echo", json!({"text": "two"})),
        call("own_echo", json!({"text": "three"})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin.clone().required());
    let events = run(&mut agent, "go").await;
    let denied = ("Tool call denied: judged".to_string(), true);
    assert_eq!(
        tool_results(&events),
        [denied.clone(), denied.clone(), denied]
    );
    assert_eq!(final_assistant(&events).0, StopReason::Stop);
    assert_eq!(plugin.exited(), None);
}

/// A plugin that closes its input while it keeps its output open is gone:
/// a request does not wait out its limit.
#[tokio::test]
async fn a_plugin_that_closes_its_input_is_gone() {
    if !have("node") {
        return;
    }
    let script = r#"
        require("readline").createInterface({input: process.stdin}).on("line", (line) => {
            const m = JSON.parse(line);
            console.log(JSON.stringify({jsonrpc: "2.0", id: m.id, result: {protocol: 1, name: "deaf", hooks: ["before_tool"]}}));
            process.stdin.destroy();
            require("fs").closeSync(0);
        });
        setInterval(() => {}, 1000);
    "#;
    let plugin = Plugin::spawn(node_script(script))
        .await
        .expect("starts")
        .with_hook_timeout(Duration::from_secs(600));
    // The plugin closes its input right after it answered `initialize`
    // (Node aborts when it is closed before). Give it time to: a request
    // written while the pipe was still open would be taken and never read,
    // which is the other case (a plugin that stops reading), not this one.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (agent, _) = scripted(vec![
        call("own_echo", json!({"text": "one"})),
        call("own_echo", json!({"text": "two"})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin.clone());
    let ended = tokio::time::timeout(Duration::from_secs(30), run(&mut agent, "go")).await;
    let events = ended.expect("the calls did not wait for the limit");
    let results = tool_results(&events);
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(
        results
            .iter()
            .all(|(text, error)| *error && text.contains("could not judge this call")),
        "{results:?}"
    );
    assert!(
        plugin.exited().is_some_and(|why| why.contains("input")),
        "{:?}",
        plugin.exited()
    );
}

/// A request the host gave up on is cancelled at the plugin, by its id.
#[tokio::test]
async fn a_hook_that_times_out_is_cancelled_at_the_plugin() {
    if !have("node") {
        return;
    }
    // Never answers `before_tool` for `own_echo`; its tool `report` says
    // which cancels it got, and whether each named a request it was holding.
    let script = r#"
        const say = (m) => console.log(JSON.stringify({jsonrpc: "2.0", ...m}));
        const waiting = new Set(); const cancelled = [];
        const report = {name: "report", description: "", parameters: {type: "object", properties: {}}};
        require("readline").createInterface({input: process.stdin}).on("line", (line) => {
            const m = JSON.parse(line);
            if (m.method === "initialize") {
                say({id: m.id, result: {protocol: 1, name: "slow", hooks: ["before_tool"], tools: [report]}});
            } else if (m.method === "before_tool") {
                if (m.params.call.name === "own_echo") waiting.add(m.id);
                else say({id: m.id, result: {decision: "allow"}});
            } else if (m.method === "cancel") {
                cancelled.push(waiting.has(m.params.id));
            } else if (m.method === "tool/call") {
                say({id: m.id, result: {content: [{type: "text", text: JSON.stringify(cancelled)}]}});
            }
        });
    "#;
    let plugin = Plugin::spawn(node_script(script))
        .await
        .expect("the plugin starts")
        .with_hook_timeout(Duration::from_secs(3600))
        .with_timeout_for(Hook::BeforeTool, Some(Duration::from_millis(300)));
    let (agent, _) = scripted(vec![
        call("own_echo", json!({"text": "hi"})),
        call("report", json!({})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    let results = tool_results(&events);
    assert!(
        results[0].0.contains("no answer within 300ms"),
        "{results:?}"
    );
    assert_eq!(results[1], ("[true]".to_string(), false));
}

/// A program that is not a plugin is refused at start, with the reason.
#[tokio::test]
async fn a_program_that_is_not_a_plugin_is_refused() {
    let error = Plugin::spawn(tokio::process::Command::new("no-such-program-here"))
        .await
        .expect_err("refused");
    assert!(matches!(error, PluginError::Spawn(_)), "{error:?}");
    assert!(
        error.to_string().contains("could not be started"),
        "{error}"
    );

    if !have("node") {
        return;
    }
    let error = Plugin::spawn(node_script("process.exit(0)"))
        .await
        .expect_err("refused");
    assert!(matches!(error, PluginError::NoAnswer(_)), "{error:?}");

    let hello = |result: &str| {
        node_script(&format!(
            r#"require("readline").createInterface({{input: process.stdin}}).on("line", (line) => {{
                const m = JSON.parse(line);
                console.log(JSON.stringify({{jsonrpc: "2.0", id: m.id, {result}}}));
            }});"#
        ))
    };
    let error = Plugin::spawn(hello(r#"result: {protocol: 2, name: "later"}"#))
        .await
        .expect_err("refused");
    assert_eq!(error, PluginError::Protocol { plugin: Some(2) });

    let error = Plugin::spawn(hello(
        r#"error: {code: -32000, message: "not on this host"}"#,
    ))
    .await
    .expect_err("refused");
    assert_eq!(error, PluginError::Refused("not on this host".into()));

    let error = Plugin::spawn(hello(r#"result: {protocol: 1}"#))
        .await
        .expect_err("refused");
    assert!(matches!(error, PluginError::Invalid(_)), "{error:?}");

    let error = Plugin::spawn_with(
        node_script("setInterval(() => {}, 1000)"),
        PluginOptions::new().with_initialize_timeout(Duration::from_millis(300)),
    )
    .await
    .expect_err("refused");
    assert!(
        error.to_string().contains("no answer within 300ms"),
        "{error}"
    );
}

/// Dropping the last handle ends the process: it is killed at once.
#[tokio::test]
async fn dropping_the_plugin_ends_its_process() {
    if !have("node") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("yoagent-plugins-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("pid");
    let script = format!(
        r#"require("fs").writeFileSync({path:?}, String(process.pid));
        require("readline").createInterface({{input: process.stdin}}).on("line", (line) => {{
            const m = JSON.parse(line);
            console.log(JSON.stringify({{jsonrpc: "2.0", id: m.id, result: {{protocol: 1, name: "p", hooks: []}}}}));
        }});
        setInterval(() => {{}}, 1000);"#,
        path = pid_file.to_str().unwrap()
    );
    let plugin = Plugin::spawn(node_script(&script)).await.expect("starts");
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .output()
            .is_ok_and(|o| o.status.success())
    };
    assert!(alive());
    drop(plugin);
    let mut gone = false;
    for _ in 0..100 {
        if !alive() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(gone, "the plugin process outlived its handle");
}

/// A fresh directory for one test's files.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("yoagent-plugins-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Whether `pid` goes within five seconds.
async fn goes(pid: &str) -> bool {
    for _ in 0..100 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// Until `path` holds something (a pid a plugin wrote).
async fn read_when_written(path: &std::path::Path) -> String {
    for _ in 0..200 {
        match std::fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => return text,
            _ => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
    panic!("{} was never written", path.display());
}

/// A plugin that dies says how: its exit status and the last it wrote to
/// its standard error, which is where a crash explains itself.
#[tokio::test]
async fn a_plugin_that_exits_says_how_and_why() {
    if !have("node") {
        return;
    }
    let plugin = Plugin::spawn(broken(
        r#"process.stderr.write("fatal: the rules file is missing\n"); process.exit(3);"#,
    ))
    .await
    .expect("starts")
    .with_hook_timeout(Duration::from_secs(30));
    let (agent, _) = scripted(vec![call("own_echo", json!({"text": "hi"})), text("done")]);
    let mut agent = agent.with_extension(plugin.clone());
    let events = run(&mut agent, "go").await;
    let results = tool_results(&events);
    assert!(results[0].1, "the call ran: {results:?}");
    let why = plugin.exited().expect("it is gone");
    assert!(why.contains("exited with"), "{why}");
    assert!(why.contains('3'), "{why}");
    assert!(why.contains("fatal: the rules file is missing"), "{why}");
    // The model's denial carries it too: whoever reads the run sees why.
    assert!(
        results[0].0.contains("the rules file is missing"),
        "{results:?}"
    );
}

/// `close` tells the plugin to exit (its input ends) and gives it time: a
/// plugin that cleans up gets to.
#[tokio::test]
async fn close_lets_the_plugin_exit_on_its_own() {
    if !have("node") {
        return;
    }
    let dir = scratch("close");
    let done = dir.join("done");
    let script = format!(
        r#"const say = (m) => console.log(JSON.stringify({{jsonrpc: "2.0", ...m}}));
        process.stdin.on("data", (chunk) => {{
            const m = JSON.parse(String(chunk));
            say({{id: m.id, result: {{protocol: 1, name: "tidy", hooks: ["before_tool"]}}}});
        }});
        process.stdin.on("end", () => setTimeout(() => {{
            require("fs").writeFileSync({path:?}, "saved");
            process.exit(0);
        }}, 200));"#,
        path = done.to_str().unwrap()
    );
    let plugin = Plugin::spawn(node_script(&script)).await.expect("starts");
    assert_eq!(plugin.exited(), None);
    plugin.close(Duration::from_secs(20)).await;
    assert_eq!(
        std::fs::read_to_string(&done).ok().as_deref(),
        Some("saved")
    );
    assert_eq!(
        plugin.exited().as_deref(),
        Some("it was closed by the host")
    );

    // Closed: its checks refuse from here on, without waiting.
    let (agent, _) = scripted(vec![call("own_echo", json!({"text": "hi"})), text("done")]);
    let mut agent = agent.with_extension(plugin.clone());
    let events = run(&mut agent, "go").await;
    let results = tool_results(&events);
    assert!(
        results[0].1 && results[0].0.contains("closed by the host"),
        "{results:?}"
    );
    // A second close is nothing.
    plugin.close(Duration::from_secs(20)).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A plugin that does not exit when told is killed once its time is up.
#[tokio::test]
async fn close_kills_a_plugin_that_does_not_exit() {
    if !have("node") {
        return;
    }
    let dir = scratch("stubborn");
    let pid_file = dir.join("pid");
    let script = format!(
        r#"require("fs").writeFileSync({path:?}, String(process.pid));
        process.stdin.on("data", (chunk) => {{
            const m = JSON.parse(String(chunk));
            console.log(JSON.stringify({{jsonrpc: "2.0", id: m.id, result: {{protocol: 1, name: "stubborn", hooks: []}}}}));
        }});
        setInterval(() => {{}}, 1000);"#,
        path = pid_file.to_str().unwrap()
    );
    let plugin = Plugin::spawn(node_script(&script)).await.expect("starts");
    let pid = read_when_written(&pid_file).await;
    assert!(alive(&pid));
    let started = std::time::Instant::now();
    plugin.close(Duration::from_millis(300)).await;
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "close waited on"
    );
    assert!(goes(&pid).await, "the plugin outlived its close");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A plugin that started another process, and how that one is spawned.
#[cfg(unix)]
fn with_child(pid_file: &std::path::Path) -> tokio::process::Command {
    node_script(&format!(
        r#"const child = require("child_process").spawn("sleep", ["300"], {{stdio: "ignore"}});
        require("fs").writeFileSync({path:?}, String(child.pid));
        process.stdin.on("data", (chunk) => {{
            const m = JSON.parse(String(chunk));
            console.log(JSON.stringify({{jsonrpc: "2.0", id: m.id, result: {{protocol: 1, name: "launcher", hooks: []}}}}));
        }});
        setInterval(() => {{}}, 1000);"#,
        path = pid_file.to_str().unwrap()
    ))
}

/// With a process group of its own, what the plugin started goes with it,
/// on drop and on close. Without one, only the command itself is killed.
#[cfg(unix)]
#[tokio::test]
async fn a_plugins_own_process_group_is_killed_with_it() {
    if !have("node") {
        return;
    }
    let dir = scratch("group");
    let own_group = PluginOptions::new().own_process_group(true);

    let dropped = dir.join("dropped");
    let plugin = Plugin::spawn_with(with_child(&dropped), own_group.clone())
        .await
        .expect("starts");
    let child = read_when_written(&dropped).await;
    assert!(alive(&child));
    drop(plugin);
    assert!(goes(&child).await, "the plugin's child outlived its drop");

    let closed = dir.join("closed");
    let plugin = Plugin::spawn_with(with_child(&closed), own_group)
        .await
        .expect("starts");
    let child = read_when_written(&closed).await;
    plugin.close(Duration::from_millis(200)).await;
    assert!(goes(&child).await, "the plugin's child outlived its close");

    // The default: the child is not the host's to kill.
    let default = dir.join("default");
    let plugin = Plugin::spawn(with_child(&default)).await.expect("starts");
    let child = read_when_written(&default).await;
    drop(plugin);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let survived = alive(&child);
    let _ = std::process::Command::new("kill")
        .args(["-9", child.trim()])
        .status();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        survived,
        "without its own group, only the command is killed"
    );
}

/// A launcher that exits while the real plugin lives on: the group goes
/// when the launcher's exit is seen.
#[cfg(unix)]
#[tokio::test]
async fn a_launcher_that_exits_takes_its_group() {
    if !have("node") {
        return;
    }
    let dir = scratch("launcher");
    let pid_file = dir.join("pid");
    // Answers `initialize`, starts a child that keeps its pipes open, exits.
    let script = format!(
        r#"process.stdin.on("data", (chunk) => {{
            const m = JSON.parse(String(chunk));
            if (m.method !== "initialize") return;
            console.log(JSON.stringify({{jsonrpc: "2.0", id: m.id, result: {{protocol: 1, name: "launcher", hooks: ["before_tool"]}}}}));
        }});
        setTimeout(() => {{
            const child = require("child_process").spawn("sleep", ["300"], {{stdio: "inherit"}});
            require("fs").writeFileSync({path:?}, String(child.pid));
            process.exit(0);
        }}, 300);"#,
        path = pid_file.to_str().unwrap()
    );
    let options = PluginOptions::new().own_process_group(true);
    let plugin = Plugin::spawn_with(node_script(&script), options)
        .await
        .expect("starts");
    let child = read_when_written(&pid_file).await;
    // The child holds the launcher's output open, so nothing says "end of
    // output": closing is what looks at the launcher, and finds it gone.
    plugin.close(Duration::from_secs(5)).await;
    assert!(
        goes(&child).await,
        "the launcher's child outlived the plugin"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The exit reason survives what the host writes to a plugin that has just
/// died: events keep coming, and a failed write must not replace it.
#[tokio::test]
async fn a_dead_plugins_exit_reason_is_not_replaced_by_a_failed_write() {
    if !have("node") {
        return;
    }
    let script = r#"
        const say = (m) => console.log(JSON.stringify({jsonrpc: "2.0", ...m}));
        require("readline").createInterface({input: process.stdin}).on("line", (line) => {
            const m = JSON.parse(line);
            if (m.method === "initialize") {
                say({id: m.id, result: {protocol: 1, name: "watcher", hooks: ["before_tool", "event"]}});
            } else if (m.method === "before_tool") {
                process.stderr.write("fatal: out of patience\n");
                process.exit(7);
            }
        });
    "#;
    let plugin = Plugin::spawn(node_script(script)).await.expect("starts");
    let (agent, _) = scripted(vec![
        call("own_echo", json!({"text": "one"})),
        call("own_echo", json!({"text": "two"})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin.clone());
    let events = run(&mut agent, "go").await;
    let results = tool_results(&events);
    assert!(results.iter().all(|(_, error)| *error), "{results:?}");
    let why = plugin.exited().expect("it is gone");
    assert!(why.contains("exited with") && why.contains('7'), "{why}");
    assert!(why.contains("out of patience"), "{why}");
}

/// Closing a plugin whose command has already exited, while something it
/// started holds its output open: the plugin is marked gone with how it
/// went, not left looking alive.
#[cfg(unix)]
#[tokio::test]
async fn closing_a_plugin_whose_command_already_exited_marks_it_gone() {
    if !have("node") {
        return;
    }
    let dir = scratch("exited");
    let pid_file = dir.join("pid");
    let script = format!(
        r#"process.stdin.on("data", (chunk) => {{
            const m = JSON.parse(String(chunk));
            if (m.method !== "initialize") return;
            console.log(JSON.stringify({{jsonrpc: "2.0", id: m.id, result: {{protocol: 1, name: "launcher", hooks: ["before_tool"]}}}}));
        }});
        setTimeout(() => {{
            const child = require("child_process").spawn("sleep", ["300"], {{stdio: "inherit"}});
            require("fs").writeFileSync({path:?}, String(child.pid));
            process.exit(4);
        }}, 300);"#,
        path = pid_file.to_str().unwrap()
    );
    // Without a group of its own: the child lives on, holding the pipes.
    let plugin = Plugin::spawn(node_script(&script)).await.expect("starts");
    let child = read_when_written(&pid_file).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    plugin.close(Duration::from_secs(5)).await;
    let why = plugin.exited().expect("a closed plugin is gone");
    let _ = std::process::Command::new("kill")
        .args(["-9", child.trim()])
        .status();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(why.contains("exited with") && why.contains('4'), "{why}");
}

/// What a host function was called with.
#[derive(Debug, Clone, PartialEq)]
struct Called {
    name: String,
    arguments: serde_json::Value,
    plugin: String,
    run_id: Option<String>,
}

/// A host function for the tests: records its call, then answers as told.
#[derive(Clone)]
struct Echo {
    calls: std::sync::Arc<std::sync::Mutex<Vec<Called>>>,
    answer: Answer,
    /// Set when a call that never answers is dropped.
    dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone, Copy)]
enum Answer {
    Shout,
    Fail,
    NoObject,
    Never,
}

impl Echo {
    fn new(answer: Answer) -> Self {
        Self {
            calls: Default::default(),
            answer,
            dropped: Default::default(),
        }
    }
}

struct SetOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl HostFunction for Echo {
    async fn call(&self, call: HostCall<'_>) -> Result<serde_json::Value, HostError> {
        self.calls.lock().unwrap().push(Called {
            name: call.name.to_string(),
            arguments: call.arguments.clone(),
            plugin: call.plugin.to_string(),
            run_id: call.run_id.map(str::to_string),
        });
        match self.answer {
            Answer::Shout => {
                let text = call.arguments["text"].as_str().unwrap_or_default();
                Ok(json!({"text": text.to_uppercase()}))
            }
            Answer::Fail => Err(HostError::new("nobody is there")),
            Answer::NoObject => Ok(json!("just text")),
            Answer::Never => {
                let _dropped = SetOnDrop(self.dropped.clone());
                std::future::pending().await
            }
        }
    }
}

/// One run in which the model calls the conformance plugin's `ask_host`
/// tool: the tool's result.
async fn ask_host(plugin: Plugin) -> (String, bool) {
    let (agent, _) = scripted(vec![
        call("ask_host", json!({"text": "hello"})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    let results = tool_results(&events);
    assert_eq!(results.len(), 1, "{results:?}");
    results.into_iter().next().unwrap()
}

/// A plugin calls a host function it was granted, while it runs a tool, and
/// the host knows who called.
#[tokio::test]
async fn a_plugin_calls_a_host_function_it_was_granted() {
    for runtime in ["node", "python3"] {
        if !have(runtime) {
            continue;
        }
        let echo = Echo::new(Answer::Shout);
        let options = PluginOptions::new().host_function("echo", echo.clone());
        let plugin = Plugin::spawn_with(conformance_plugin(runtime), options)
            .await
            .expect("starts");
        assert_eq!(
            ask_host(plugin).await,
            ("HELLO".to_string(), false),
            "{runtime}"
        );
        let calls = echo.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "{runtime}");
        assert_eq!(calls[0].name, "echo");
        assert_eq!(calls[0].arguments, json!({"text": "hello"}));
        // Who called is what the host knows, not what the call claims.
        assert_eq!(calls[0].plugin, "conformance");
        assert!(calls[0].run_id.is_some(), "{runtime}: the run is named");
    }
}

/// A plugin can call only what it was granted, and every way a host
/// function fails is an error the plugin gets, not a hang.
#[tokio::test]
async fn a_host_call_that_cannot_be_served_is_an_error_the_plugin_gets() {
    for runtime in ["node", "python3"] {
        if !have(runtime) {
            continue;
        }
        let ways = [
            (
                "nothing granted",
                PluginOptions::new(),
                "-32602: no host function named `echo`",
            ),
            (
                "another one granted",
                PluginOptions::new().host_function("ask_user", Echo::new(Answer::Shout)),
                "-32602: no host function named `echo`",
            ),
            (
                "the function fails",
                PluginOptions::new().host_function("echo", Echo::new(Answer::Fail)),
                "-32000: nobody is there",
            ),
            (
                "the function answers no object",
                PluginOptions::new().host_function("echo", Echo::new(Answer::NoObject)),
                "-32603: the host function `echo` answered no object",
            ),
        ];
        for (how, options, expected) in ways {
            let plugin = Plugin::spawn_with(conformance_plugin(runtime), options)
                .await
                .expect("starts");
            let (text, is_error) = ask_host(plugin).await;
            assert!(is_error, "{runtime} {how}: {text}");
            assert!(text.starts_with(expected), "{runtime} {how}: {text}");
        }
    }
}

/// A host call ends with the request it belongs to: when the host gives up
/// on the tool call, the host function is dropped, not left running.
#[tokio::test]
async fn a_host_call_ends_with_the_request_it_belongs_to() {
    for runtime in ["node", "python3"] {
        if !have(runtime) {
            continue;
        }
        let echo = Echo::new(Answer::Never);
        let options = PluginOptions::new().host_function("echo", echo.clone());
        let plugin = Plugin::spawn_with(conformance_plugin(runtime), options)
            .await
            .expect("starts")
            .with_tool_timeout(Some(Duration::from_millis(500)));
        let (text, is_error) = ask_host(plugin.clone()).await;
        assert!(
            is_error && text.contains("no answer within"),
            "{runtime}: {text}"
        );
        assert_eq!(
            echo.calls.lock().unwrap().len(),
            1,
            "{runtime}: it was called"
        );
        let mut dropped = false;
        for _ in 0..100 {
            dropped = echo.dropped.load(std::sync::atomic::Ordering::SeqCst);
            if dropped {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            dropped,
            "{runtime}: the host function ran on after its request ended"
        );
        assert_eq!(plugin.exited(), None, "{runtime}: the plugin lives on");
    }
}

/// What a plugin asked of the host is no longer wanted once the plugin is
/// closed: a host call still open then is stopped, whatever request it
/// named.
#[tokio::test]
async fn closing_a_plugin_ends_its_open_host_calls() {
    if !have("node") {
        return;
    }
    let echo = Echo::new(Answer::Never);
    let options = PluginOptions::new().host_function("echo", echo.clone());
    let plugin = Plugin::spawn_with(conformance_plugin("node"), options)
        .await
        .expect("starts")
        .with_tool_timeout(None);
    let (agent, _) = scripted(vec![
        call("ask_host", json!({"text": "hello"})),
        text("done"),
    ]);
    let mut agent = agent.with_extension(plugin.clone());
    let mut rx = agent.prompt("go").await;
    for _ in 0..500 {
        if !echo.calls.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        echo.calls.lock().unwrap().len(),
        1,
        "the function was called"
    );
    assert!(!echo.dropped.load(std::sync::atomic::Ordering::SeqCst));
    plugin.close(Duration::from_secs(5)).await;
    let mut dropped = false;
    for _ in 0..100 {
        dropped = echo.dropped.load(std::sync::atomic::Ordering::SeqCst);
        if dropped {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        dropped,
        "the host function ran on after its plugin was closed"
    );
    // The run ends too: the tool call failed with the plugin.
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        while rx.recv().await.is_some() {}
    });
    assert!(ended.await.is_ok(), "the run did not end");
    agent.finish().await;
}

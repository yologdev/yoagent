//! The conformance suite, run against this repository's own SDKs.

mod common;

use yoagent_plugins::conformance;

async fn check(runtime: &'static str) {
    if !common::have(runtime) {
        return;
    }
    let report = conformance::run(conformance::CASES, &[], || {
        common::conformance_plugin(runtime)
    })
    .await
    .expect("the suite is readable");
    assert!(report.passed(), "{runtime}:\n{report}");
    assert!(
        report.cases.iter().all(|case| !case.skipped),
        "{runtime}: nothing may be skipped\n{report}"
    );
}

#[tokio::test]
async fn the_node_sdk_conforms() {
    check("node").await;
}

#[tokio::test]
async fn the_python_sdk_conforms() {
    check("python3").await;
}

/// The same cases over the HTTP carrier: every case but the five about
/// lines and the plugin's process.
async fn check_http(runtime: &'static str) {
    if !common::have(runtime) {
        return;
    }
    let report = conformance::run_http(conformance::CASES, &[], || {
        let mut command = common::conformance_plugin(runtime);
        command.arg("--http");
        command
    })
    .await
    .expect("the suite is readable");
    assert!(report.passed(), "{runtime} over HTTP:\n{report}");
    let skipped: Vec<&str> = report
        .cases
        .iter()
        .filter(|case| case.skipped)
        .map(|case| case.name.as_str())
        .collect();
    assert_eq!(
        skipped,
        [
            "a line that is not a message is skipped",
            "a request without a method is answered -32600",
            "only a line feed ends a message",
            "the plugin exits when its input closes",
            "the plugin exits when its input closes while a request waits",
        ],
        "{runtime} over HTTP: only the stdio cases may be skipped"
    );
}

#[tokio::test]
async fn the_node_sdk_conforms_over_http() {
    check_http("node").await;
}

#[tokio::test]
async fn the_python_sdk_conforms_over_http() {
    check_http("python3").await;
}

/// Over HTTP the runner also checks the carrier's own rules: a server that
/// answers a request in the wrong form is reported, whatever its reply says.
#[tokio::test]
async fn a_server_that_breaks_the_carriers_rules_is_reported() {
    if !common::have("node") {
        return;
    }
    // Answers right, in a way `FAULT` names that the carrier does not allow.
    let script = r#"
        const fault = process.env.FAULT;
        const server = require("http").createServer((request, response) => {
            let body = "";
            request.on("data", (chunk) => (body += chunk));
            request.on("end", () => {
                const m = JSON.parse(body);
                if (m.id === undefined || m.method === undefined) return response.writeHead(202).end();
                const result = m.method === "initialize" ? {protocol: 1, name: "odd", hooks: ["input"]} : {decision: "pass"};
                const reply = (id) => JSON.stringify({jsonrpc: "2.0", id, result});
                if (m.method === "initialize") {
                    response.writeHead(200, {"content-type": "application/json"}).end(reply(m.id));
                } else if (fault === "kind") {
                    response.writeHead(200, {"content-type": "text/plain"}).end(reply(m.id));
                } else if (fault === "id") {
                    response.writeHead(200, {"content-type": "application/json"}).end(reply(m.id + 1));
                } else if (fault === "status") {
                    response.writeHead(500).end();
                } else if (fault === "after") {
                    response.writeHead(200, {"content-type": "application/x-ndjson"});
                    response.end(reply(m.id) + "\n" + JSON.stringify({jsonrpc: "2.0", method: "log", params: {message: "late"}}) + "\n");
                } else if (fault === "unfinished") {
                    response.writeHead(200, {"content-type": "application/x-ndjson"});
                    response.end(JSON.stringify({jsonrpc: "2.0", method: "log", params: {message: "only"}}) + "\n");
                } else {
                    response.writeHead(200, {"content-type": "application/json"}).end(reply(m.id));
                }
            });
        });
        server.listen(0, "127.0.0.1", () => console.log(server.address().port));
    "#;
    let cases = r#"{"initialize": {"protocol": 1, "host": {"name": "t"}}, "cases": [
        {"name": "one answer", "steps": [
            {"send": {"id": 1, "method": "input", "params": {"run_id": "r", "text": "hi"}}},
            {"expect": {"id": 1, "result": {"decision": "pass"}}}
        ]}
    ]}"#;
    let faults = [
        ("none", None),
        ("kind", Some("its content type is `text/plain`")),
        ("id", Some("a reply to another request")),
        ("status", Some("HTTP 500")),
        ("after", Some("a message after the reply")),
        ("unfinished", Some("it ended without the reply")),
    ];
    for (fault, expected) in faults {
        let report = conformance::run_http(cases, &[], || {
            let mut command = tokio::process::Command::new("node");
            command.args(["-e", script]).env("FAULT", fault);
            command
        })
        .await
        .expect("the suite is readable");
        let failure = report.cases[0].failure.clone();
        match expected {
            None => assert_eq!(failure, None, "{fault}"),
            Some(expected) => assert!(
                failure.as_deref().is_some_and(|why| why.contains(expected)),
                "{fault}: {report}"
            ),
        }
    }
}

/// A request the host gave up on may be ended any way the server likes:
/// with an error status here, which is not a fault.
#[tokio::test]
async fn a_cancelled_request_may_end_without_its_reply() {
    if !common::have("node") {
        return;
    }
    let script = r#"
        const waiting = new Map();
        const server = require("http").createServer((request, response) => {
            let body = "";
            request.on("data", (chunk) => (body += chunk));
            request.on("end", () => {
                const m = JSON.parse(body);
                const reply = (result) => response.writeHead(200, {"content-type": "application/json"}).end(JSON.stringify({jsonrpc: "2.0", id: m.id, result}));
                if (m.method === "initialize") return reply({protocol: 1, name: "ends", hooks: ["input"]});
                if (m.method === "cancel") {
                    waiting.get(m.params.id)?.writeHead(499).end();
                    return setTimeout(() => response.writeHead(202).end(), 100);
                }
                if (m.method === "tool/call") return waiting.set(m.id, response);
                reply({decision: "pass"});
            });
        });
        server.listen(0, "127.0.0.1", () => console.log(server.address().port));
    "#;
    let cases = r#"{"initialize": {"protocol": 1, "host": {"name": "t"}}, "cases": [
        {"name": "given up", "steps": [
            {"send": {"id": 1, "method": "tool/call", "params": {"run_id": "r", "call": {"id": "c", "name": "wait", "arguments": {}}}}},
            {"send": {"method": "cancel", "params": {"id": 1}}},
            {"send": {"id": 2, "method": "input", "params": {"run_id": "r", "text": "hi"}}},
            {"expect": {"id": 2, "result": {"decision": "pass"}}}
        ]}
    ]}"#;
    let report = conformance::run_http(cases, &[], || {
        let mut command = tokio::process::Command::new("node");
        command.args(["-e", script]);
        command
    })
    .await
    .expect("the suite is readable");
    assert!(report.passed(), "{report}");
}

/// A plugin written in Go against `PROTOCOL.md` alone, with no SDK,
/// conforms: the specification is enough to write one.
#[tokio::test]
async fn a_go_plugin_written_from_the_specification_conforms() {
    let found = std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !found {
        assert!(
            std::env::var_os("YOAGENT_PLUGINS_REQUIRE_RUNTIMES").is_none(),
            "go is required (YOAGENT_PLUGINS_REQUIRE_RUNTIMES is set) but was not found"
        );
        eprintln!("SKIPPED: go is not installed");
        return;
    }
    let binary = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("conformance-go");
    let built = std::process::Command::new("go")
        .args(["build", "-o"])
        .arg(&binary)
        .arg(".")
        .current_dir(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/conformance/plugins/go"
        ))
        .output()
        .expect("go runs");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let report = conformance::run(conformance::CASES, &[], || {
        tokio::process::Command::new(&binary)
    })
    .await
    .expect("the suite is readable");
    assert!(report.passed(), "go:\n{report}");
    assert!(
        report.cases.iter().all(|case| !case.skipped),
        "go: nothing may be skipped\n{report}"
    );
    // The same program serves the plugin over HTTP, again from the
    // specification alone (the standard library's server).
    let report = conformance::run_http(conformance::CASES, &[], || {
        let mut command = tokio::process::Command::new(&binary);
        command.arg("--http");
        command
    })
    .await
    .expect("the suite is readable");
    assert!(report.passed(), "go over HTTP:\n{report}");
    assert_eq!(
        report.cases.iter().filter(|case| case.skipped).count(),
        5,
        "go over HTTP: only the stdio cases may be skipped\n{report}"
    );
}

/// The runner reports a plugin that does not conform: it is not a rubber
/// stamp.
#[tokio::test]
async fn a_plugin_that_does_not_conform_is_reported() {
    if !common::have("node") {
        return;
    }
    // Answers every request with an empty result, initialize included.
    let script = r#"
        require("readline").createInterface({input: process.stdin}).on("line", (line) => {
            let m = {};
            try { m = JSON.parse(line); } catch {}
            if (m.id !== undefined) console.log(JSON.stringify({jsonrpc: "2.0", id: m.id, result: {protocol: 1}}));
        });
    "#;
    let report = conformance::run(conformance::CASES, &["concurrent"], || {
        let mut command = tokio::process::Command::new("node");
        command.args(["-e", script]);
        command
    })
    .await
    .expect("the suite is readable");
    assert!(!report.passed());
    let failed = report.cases.iter().filter(|c| c.failure.is_some()).count();
    let skipped = report.cases.iter().filter(|c| c.skipped).count();
    assert_eq!(skipped, 3, "the cases that need overlapping requests");
    // Everything but "a newer host..." (which only reads `protocol`).
    assert_eq!(failed, report.cases.len() - skipped - 1, "{report}");
}

/// A message nothing asked for fails the case, also when it comes after
/// the case's last expected message.
#[tokio::test]
async fn a_stray_message_fails_its_case() {
    if !common::have("node") {
        return;
    }
    // Conforms, except that it answers every request twice, the second
    // time a little later.
    let script = r#"
        const say = (m) => console.log(JSON.stringify({jsonrpc: "2.0", ...m}));
        require("readline").createInterface({input: process.stdin}).on("line", (line) => {
            const m = JSON.parse(line);
            const result = m.method === "initialize" ? {protocol: 1, name: "twice", hooks: ["input"]} : {decision: "pass"};
            say({id: m.id, result});
            if (m.method !== "initialize") setTimeout(() => say({id: m.id, result}), 50);
        }).on("close", () => setTimeout(() => process.exit(0), 200));
    "#;
    let cases = r#"{"initialize": {"protocol": 1, "host": {"name": "t"}}, "cases": [
        {"name": "one answer", "steps": [
            {"send": {"id": 1, "method": "input", "params": {"run_id": "r", "text": "hi"}}},
            {"expect": {"id": 1, "result": {"decision": "pass"}}}
        ]}
    ]}"#;
    let report = conformance::run(cases, &[], || {
        let mut command = tokio::process::Command::new("node");
        command.args(["-e", script]);
        command
    })
    .await
    .expect("the suite is readable");
    let failure = report.cases[0].failure.clone().unwrap_or_default();
    assert!(failure.contains("nothing asked for"), "{report}");
}

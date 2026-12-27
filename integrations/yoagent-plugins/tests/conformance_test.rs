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

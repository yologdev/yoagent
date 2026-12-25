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
    assert_eq!(skipped, 2, "the two cases that need overlapping requests");
    // Everything but "a newer host..." (which only reads `protocol`).
    assert_eq!(failed, report.cases.len() - skipped - 1, "{report}");
}

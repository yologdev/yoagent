//! Checks a plugin SDK against the protocol.
//!
//! The suite is data: [`CASES`] (`conformance/cases.json`) lists messages to
//! send to the **conformance plugin** (`conformance/README.md` says what it
//! must do) and the replies to expect. This module is one runner for it; the
//! file needs no yoagent, so a runner in another language works as well.
//!
//! ```no_run
//! # async fn demo() -> Result<(), String> {
//! use yoagent_plugins::conformance;
//!
//! let report = conformance::run(conformance::CASES, &[], || {
//!     let mut command = tokio::process::Command::new("node");
//!     command.arg("my-conformance-plugin.mjs");
//!     command
//! })
//! .await?;
//! assert!(report.passed(), "{report}");
//! # Ok(()) }
//! ```

use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// The suite's cases, as shipped with this crate.
pub const CASES: &str = include_str!("../conformance/cases.json");

/// How long the runner waits for an expected message, and for the plugin to
/// exit when its input closes.
const WAIT: Duration = Duration::from_secs(10);

/// One case's result.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CaseResult {
    /// The case's name.
    pub name: String,
    /// What went wrong; `None` when the case passed.
    pub failure: Option<String>,
    /// The case was left out: it needs something the caller said the plugin
    /// does not do.
    pub skipped: bool,
}

/// The results of every case.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Report {
    /// One entry per case, in the suite's order.
    pub cases: Vec<CaseResult>,
}

impl Report {
    /// Whether no case failed.
    pub fn passed(&self) -> bool {
        self.cases.iter().all(|case| case.failure.is_none())
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for case in &self.cases {
            match (&case.failure, case.skipped) {
                (Some(why), _) => writeln!(f, "FAIL  {}: {why}", case.name)?,
                (None, true) => writeln!(f, "skip  {}", case.name)?,
                (None, false) => writeln!(f, "ok    {}", case.name)?,
            }
        }
        let failed = self.cases.iter().filter(|c| c.failure.is_some()).count();
        let skipped = self.cases.iter().filter(|c| c.skipped).count();
        write!(
            f,
            "{} cases: {} passed, {failed} failed, {skipped} skipped",
            self.cases.len(),
            self.cases.len() - failed - skipped
        )
    }
}

/// Run every case of `cases` (the suite's JSON; [`CASES`] is the shipped
/// one) against the plugin `command` starts. Each case gets a fresh process.
///
/// A case that lists a requirement named in `lacks` is skipped: pass
/// `&["concurrent"]` for a plugin that handles one request at a time.
///
/// `Err` means the suite itself could not be read.
pub async fn run(
    cases: &str,
    lacks: &[&str],
    command: impl Fn() -> Command,
) -> Result<Report, String> {
    let suite: Value =
        serde_json::from_str(cases).map_err(|e| format!("the suite is not JSON: {e}"))?;
    let initialize = suite
        .get("initialize")
        .cloned()
        .ok_or("the suite has no `initialize`")?;
    let list = suite
        .get("cases")
        .and_then(Value::as_array)
        .ok_or("the suite has no `cases`")?;
    let mut report = Report { cases: Vec::new() };
    for case in list {
        let name = case["name"].as_str().unwrap_or("(unnamed)").to_string();
        let skipped = case["requires"].as_array().is_some_and(|needs| {
            needs
                .iter()
                .any(|n| lacks.contains(&n.as_str().unwrap_or("")))
        });
        let failure = if skipped {
            None
        } else {
            run_case(case, &initialize, command()).await.err()
        };
        report.cases.push(CaseResult {
            name,
            failure,
            skipped,
        });
    }
    Ok(report)
}

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
    /// Messages read while looking for another one.
    seen: Vec<Value>,
    /// The id of the plugin's request the case last expected: what
    /// `"id": "$request"` in a later `send` stands for.
    request: Option<Value>,
    /// Ids of the requests the case cancelled: the plugin may still answer
    /// those, or not.
    cancelled: Vec<Value>,
}

impl Session {
    async fn send_line(&mut self, line: &str) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("the plugin's input is closed")?;
        let write = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await
        };
        match tokio::time::timeout(WAIT, write).await {
            Ok(written) => written.map_err(|e| format!("could not write to the plugin: {e}")),
            Err(_) => Err("the plugin does not read its input".into()),
        }
    }

    async fn send(&mut self, message: &Value) -> Result<(), String> {
        let mut message = message.clone();
        message["jsonrpc"] = json!("2.0");
        if message.get("id") == Some(&json!("$request")) {
            let id = self.request.clone();
            message["id"] = id.ok_or("`$request` before any request of the plugin was expected")?;
        }
        if message.get("method") == Some(&json!("cancel")) && message.get("id").is_none() {
            self.cancelled.push(message["params"]["id"].clone());
        }
        self.send_line(&message.to_string()).await
    }

    /// The next message `wanted` accepts, from those already read or from
    /// the plugin. `Ok(None)`: none came in `wait`.
    async fn next(
        &mut self,
        wanted: impl Fn(&Value) -> bool,
        wait: Duration,
    ) -> Result<Option<Value>, String> {
        if let Some(at) = self.seen.iter().position(&wanted) {
            return Ok(Some(self.seen.remove(at)));
        }
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let line = match tokio::time::timeout_at(deadline, self.lines.next_line()).await {
                Err(_) => return Ok(None),
                Ok(Err(e)) => return Err(format!("the plugin's output could not be read: {e}")),
                Ok(Ok(None)) => return Err("the plugin closed its output".into()),
                Ok(Ok(Some(line))) => line,
            };
            let message: Value = serde_json::from_str(&line)
                .map_err(|_| format!("the plugin wrote a line that is not JSON: {line}"))?;
            if message.get("jsonrpc") != Some(&json!("2.0")) {
                return Err(format!("a message without `\"jsonrpc\": \"2.0\"`: {line}"));
            }
            if wanted(&message) {
                return Ok(Some(message));
            }
            self.seen.push(message);
        }
    }
}

impl Session {
    /// Read the plugin's output to its end, keeping the messages.
    async fn drain(&mut self, wait: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let line = match tokio::time::timeout_at(deadline, self.lines.next_line()).await {
                Err(_) => {
                    return Err("the plugin did not close its output after its input closed".into())
                }
                Ok(Err(e)) => return Err(format!("the plugin's output could not be read: {e}")),
                Ok(Ok(None)) => return Ok(()),
                Ok(Ok(Some(line))) => line,
            };
            if line.trim().is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(&line)
                .map_err(|_| format!("the plugin wrote a line that is not JSON: {line}"))?;
            self.seen.push(message);
        }
    }
}

/// Whether `message` is what `expected` is about: the reply with its id, or
/// the notification with its method.
fn same_message(expected: &Value, message: &Value) -> bool {
    match expected.get("id") {
        Some(id) => message.get("id") == Some(id) && message.get("method").is_none(),
        None => message.get("id").is_none() && message.get("method") == expected.get("method"),
    }
}

async fn run_case(case: &Value, initialize: &Value, mut command: Command) -> Result<(), String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|e| format!("the plugin could not be started: {e}"))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped");
    let mut session = Session {
        child,
        stdin,
        lines: BufReader::new(stdout).lines(),
        seen: Vec::new(),
        request: None,
        cancelled: Vec::new(),
    };
    if case.get("initialize") != Some(&json!(false)) {
        let hello = json!({"id": 0, "method": "initialize", "params": initialize});
        session.send(&hello).await?;
        let expected = json!({"id": 0, "result": {"protocol": 1}});
        expect(&mut session, &expected).await?;
    }
    let steps = case["steps"].as_array().ok_or("the case has no steps")?;
    for (at, step) in steps.iter().enumerate() {
        run_step(&mut session, step)
            .await
            .map_err(|e| format!("step {}: {e}", at + 1))?;
    }
    // Read whatever else the plugin wrote: its input is closed, so it exits
    // and its output ends.
    session.stdin = None;
    session.drain(WAIT).await?;
    // Everything the plugin sent must have been expected: a reply to a
    // notification, a second reply, or a request of its own is a fault. Its
    // log lines, and an answer to a request the case cancelled, are not.
    let stray = session.seen.iter().find(|message| {
        let is_log = message.get("id").is_none() && message.get("method") == Some(&json!("log"));
        let to_cancelled = message.get("method").is_none()
            && message
                .get("id")
                .is_some_and(|id| session.cancelled.contains(id));
        !is_log && !to_cancelled
    });
    match stray {
        Some(message) => Err(format!(
            "the plugin sent a message nothing asked for: {message}"
        )),
        None => Ok(()),
    }
}

async fn expect(session: &mut Session, expected: &Value) -> Result<(), String> {
    let found = session
        .next(|message| same_message(expected, message), WAIT)
        .await?;
    let Some(found) = found else {
        return Err(format!("no message came for {expected}"));
    };
    matches(expected, &found, "").map_err(|e| format!("{e}; the plugin sent {found}"))
}

async fn run_step(session: &mut Session, step: &Value) -> Result<(), String> {
    if let Some(message) = step.get("send") {
        session.send(message).await
    } else if let Some(line) = step.get("send_line").and_then(Value::as_str) {
        session.send_line(line).await
    } else if let Some(expected) = step.get("expect") {
        expect(session, expected).await
    } else if let Some(expected) = step.get("expect_request") {
        // A request of the plugin's own: it has a method and an id.
        let method = expected.get("method");
        let is_it = |message: &Value| {
            message.get("method") == method && message.get("id").is_some_and(|id| !id.is_null())
        };
        let found = session.next(is_it, WAIT).await?;
        let Some(found) = found else {
            return Err(format!("the plugin sent no request {expected}"));
        };
        session.request = found.get("id").cloned();
        matches(expected, &found, "").map_err(|e| format!("{e}; the plugin sent {found}"))
    } else if step.get("close").is_some() {
        // Closing its input is how the host tells the plugin to exit.
        session.stdin = None;
        match tokio::time::timeout(WAIT, session.child.wait()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(format!("could not wait for the plugin: {e}")),
            Err(_) => Err("the plugin did not exit after its input closed".into()),
        }
    } else {
        Err(format!("a step this runner does not know: {step}"))
    }
}

/// Whether `actual` is what `expected` describes.
///
/// - An object: every member of `expected` matches the same member of
///   `actual`; `actual` may have more.
/// - A list: every item of `expected` matches some item of `actual`.
/// - `{"$exactly": [...]}`: a list of that length whose items match in
///   order.
/// - `{"$any": "string"}` (or `number`, `boolean`, `object`, `array`): a
///   value of that type.
/// - `{"$absent": true}`: the member is missing or `null`.
/// - Anything else: equal.
fn matches(expected: &Value, actual: &Value, path: &str) -> Result<(), String> {
    let at = if path.is_empty() { "the message" } else { path };
    if let Some(kind) = expected.get("$any").and_then(Value::as_str) {
        let is = match kind {
            "string" => actual.is_string(),
            "number" => actual.is_number(),
            "boolean" => actual.is_boolean(),
            "object" => actual.is_object(),
            "array" => actual.is_array(),
            _ => return Err(format!("{at}: the suite names an unknown type `{kind}`")),
        };
        return if is {
            Ok(())
        } else {
            Err(format!("{at} should be a {kind}"))
        };
    }
    if let Some(items) = expected.get("$exactly").and_then(Value::as_array) {
        let Some(actual) = actual
            .as_array()
            .filter(|actual| actual.len() == items.len())
        else {
            return Err(format!("{at} should be a list of {} items", items.len()));
        };
        for (index, (want, got)) in items.iter().zip(actual).enumerate() {
            matches(want, got, &format!("{path}/{index}"))?;
        }
        return Ok(());
    }
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            for (key, want) in expected {
                let path = format!("{path}/{key}");
                let got = actual.get(key).filter(|got| !got.is_null());
                if want.get("$absent") == Some(&json!(true)) {
                    if got.is_some() {
                        return Err(format!("{path} should be absent"));
                    }
                    continue;
                }
                let Some(got) = got else {
                    return Err(format!("{path} is missing"));
                };
                matches(want, got, &path)?;
            }
            Ok(())
        }
        (Value::Array(expected), Value::Array(actual)) => {
            for want in expected {
                if !actual.iter().any(|got| matches(want, got, path).is_ok()) {
                    return Err(format!("{at} has no item like {want}"));
                }
            }
            Ok(())
        }
        (want, got) if want == got => Ok(()),
        (want, _) => Err(format!("{at} should be {want}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_is_by_subset() {
        let actual = json!({"id": 1, "result": {"a": 1, "b": [{"n": "x", "m": 2}, {"n": "y"}]}});
        assert!(matches(&json!({"result": {"a": 1}}), &actual, "").is_ok());
        assert!(matches(&json!({"result": {"b": [{"n": "y"}]}}), &actual, "").is_ok());
        assert!(matches(&json!({"result": {"a": {"$any": "number"}}}), &actual, "").is_ok());
        assert!(matches(&json!({"error": {"$absent": true}}), &actual, "").is_ok());

        let wrong = matches(&json!({"result": {"a": 2}}), &actual, "").unwrap_err();
        assert_eq!(wrong, "/result/a should be 2");
        assert!(matches(&json!({"result": {"b": [{"n": "z"}]}}), &actual, "").is_err());
        assert!(matches(&json!({"result": {"c": 1}}), &actual, "").is_err());
        assert!(matches(&json!({"result": {"$absent": true}}), &actual, "").is_err());
        assert!(matches(&json!({"result": {"a": {"$any": "string"}}}), &actual, "").is_err());

        // A list matches by containment unless the case says exactly.
        let exactly = |items: Value| json!({"result": {"b": {"$exactly": items}}});
        assert!(matches(&exactly(json!([{"n": "x"}, {"n": "y"}])), &actual, "").is_ok());
        assert!(matches(&exactly(json!([{"n": "y"}, {"n": "x"}])), &actual, "").is_err());
        assert!(matches(&exactly(json!([{"n": "x"}])), &actual, "").is_err());
    }

    #[test]
    fn the_shipped_suite_is_well_formed() {
        let suite: Value = serde_json::from_str(CASES).expect("JSON");
        assert_eq!(suite["protocol"], 1);
        let cases = suite["cases"].as_array().expect("cases");
        assert!(!cases.is_empty());
        let mut names = std::collections::HashSet::new();
        for case in cases {
            let name = case["name"].as_str().expect("a name");
            assert!(names.insert(name), "two cases named {name}");
            for step in case["steps"].as_array().expect("steps") {
                let known = ["send", "send_line", "expect", "expect_request", "close"];
                assert!(
                    known.iter().any(|key| step.get(key).is_some()),
                    "{name}: an unknown step {step}"
                );
            }
        }
    }
}

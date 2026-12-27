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
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use yoagent::http::reqwest;
use yoagent::http::reqwest::header::{ACCEPT, CONTENT_TYPE};

/// The suite's cases, as shipped with this crate.
pub const CASES: &str = include_str!("../conformance/cases.json");

/// How long the runner waits for an expected message, and for the plugin to
/// exit when its input closes.
const WAIT: Duration = Duration::from_secs(10);

/// Over HTTP, how long after a request the runner sends a `cancel` that
/// names it: long enough for the request to have arrived.
const GIVE_UP_AFTER: Duration = Duration::from_millis(250);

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
    run_on(cases, lacks, command, false).await
}

/// [`run`], over the HTTP carrier (`PROTOCOL.md`, "HTTP").
///
/// `command` starts a server for the conformance plugin, which must write
/// where it listens as the first line of its standard output: a port number
/// (then `http://127.0.0.1:<port>/` is asked) or a whole URL. Each case
/// gets a fresh server, so what a plugin keeps between cases does not
/// matter.
///
/// The cases that are about lines and about the plugin's process (they
/// require `stdio`) are skipped. Besides each case's own expectations, the
/// runner checks what the carrier asks of a server: a request is answered
/// `2xx` as `application/json` (the reply) or `application/x-ndjson` (lines,
/// the reply last, after which the body ends), the reply carries the
/// request's id, and every other message is taken with a `2xx`. A session
/// the server names is sent back with every later message. A request the
/// case cancels has its connection closed, as a host does.
pub async fn run_http(
    cases: &str,
    lacks: &[&str],
    command: impl Fn() -> Command,
) -> Result<Report, String> {
    let mut lacks = lacks.to_vec();
    lacks.push("stdio");
    run_on(cases, &lacks, command, true).await
}

async fn run_on(
    cases: &str,
    lacks: &[&str],
    command: impl Fn() -> Command,
    http: bool,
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
            run_case(case, &initialize, command(), http).await.err()
        };
        report.cases.push(CaseResult {
            name,
            failure,
            skipped,
        });
    }
    Ok(report)
}

/// How the runner and the plugin exchange messages.
enum Wire {
    Stdio {
        stdin: Option<ChildStdin>,
        lines: Lines<BufReader<ChildStdout>>,
    },
    Http(Http),
}

/// The header a server names a session with.
const SESSION: &str = "yoagent-plugin-session";

/// What the plugin sent, or what was wrong with how it sent it.
type Received = Result<Value, String>;

struct Http {
    client: reqwest::Client,
    url: String,
    session: Option<String>,
    /// Every response is read on a task of its own, which puts the
    /// messages it carries here.
    received: mpsc::UnboundedReceiver<Received>,
    from_responses: mpsc::UnboundedSender<Received>,
    /// The requests sent, and the task reading each one's response.
    open: Vec<(Value, JoinHandle<()>)>,
    /// Ids of the requests whose reply has been read.
    replied: Arc<Mutex<Vec<Value>>>,
    /// Ids of the requests the case gave up on. A server may end such a
    /// response any way it likes: what is wrong with it is not reported.
    given_up: Arc<Mutex<Vec<Value>>>,
}

struct Session {
    child: Child,
    wire: Wire,
    /// Messages read while looking for another one.
    seen: Vec<Value>,
    /// The id of the plugin's request the case last expected: what
    /// `"id": "$request"` in a later `send` stands for.
    request: Option<Value>,
    /// Ids of the requests the case cancelled: the plugin may still answer
    /// those, or not.
    cancelled: Vec<Value>,
}

/// One line of the plugin's, as a message.
fn message_of(line: &str) -> Result<Value, String> {
    let message: Value = serde_json::from_str(line)
        .map_err(|_| format!("the plugin wrote a line that is not JSON: {line}"))?;
    if message.get("jsonrpc") != Some(&json!("2.0")) {
        return Err(format!("a message without `\"jsonrpc\": \"2.0\"`: {line}"));
    }
    Ok(message)
}

impl Session {
    async fn send_line(&mut self, line: &str) -> Result<(), String> {
        let Wire::Stdio { stdin, .. } = &mut self.wire else {
            return Err("a line as it is can only be sent over stdio".into());
        };
        let stdin = stdin.as_mut().ok_or("the plugin's input is closed")?;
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
        let cancels = (message.get("method") == Some(&json!("cancel"))
            && message.get("id").is_none())
        .then(|| message["params"]["id"].clone());
        if let Some(id) = &cancels {
            self.cancelled.push(id.clone());
        }
        match &mut self.wire {
            Wire::Stdio { .. } => self.send_line(&message.to_string()).await,
            Wire::Http(http) => {
                // Each message has a connection of its own, so a `cancel`
                // can overtake the request it names. A host gives up some
                // time after it asked; so does the runner.
                if let Some(id) = cancels.as_ref().filter(|id| http.is_open(id)) {
                    tokio::time::sleep(GIVE_UP_AFTER).await;
                    http.given_up.lock().unwrap().push(id.clone());
                }
                http.post(message).await?;
                // A host that gives up also closes the request's connection.
                if let Some(id) = cancels {
                    http.hang_up(&id);
                }
                Ok(())
            }
        }
    }

    /// The plugin's next message; `Ok(None)` when none came by `deadline`.
    async fn read(&mut self, deadline: tokio::time::Instant) -> Result<Option<Value>, String> {
        match &mut self.wire {
            Wire::Stdio { lines, .. } => {
                match tokio::time::timeout_at(deadline, lines.next_line()).await {
                    Err(_) => Ok(None),
                    Ok(Err(e)) => Err(format!("the plugin's output could not be read: {e}")),
                    Ok(Ok(None)) => Err("the plugin closed its output".into()),
                    Ok(Ok(Some(line))) => message_of(&line).map(Some),
                }
            }
            Wire::Http(http) => {
                match tokio::time::timeout_at(deadline, http.received.recv()).await {
                    Err(_) => Ok(None),
                    // The runner holds a sender itself: the channel stays open.
                    Ok(None) => Ok(None),
                    Ok(Some(received)) => received.map(Some),
                }
            }
        }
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
            let Some(message) = self.read(deadline).await? else {
                return Ok(None);
            };
            if wanted(&message) {
                return Ok(Some(message));
            }
            self.seen.push(message);
        }
    }

    /// End the case: read everything else the plugin sent, keeping the
    /// messages.
    async fn drain(&mut self, wait: Duration) -> Result<(), String> {
        match &mut self.wire {
            Wire::Stdio { stdin, lines } => {
                // Its input is closed, so it exits and its output ends.
                *stdin = None;
                let deadline = tokio::time::Instant::now() + wait;
                loop {
                    let line = match tokio::time::timeout_at(deadline, lines.next_line()).await {
                        Err(_) => {
                            return Err(
                                "the plugin did not close its output after its input closed".into(),
                            )
                        }
                        Ok(Err(e)) => {
                            return Err(format!("the plugin's output could not be read: {e}"))
                        }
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
            Wire::Http(http) => {
                // A response whose reply came must end; one still waiting
                // (a request the case cancelled, or left open) is hung up.
                for (id, response) in std::mem::take(&mut http.open) {
                    let replied = http.replied.lock().unwrap().contains(&id);
                    if !replied {
                        response.abort();
                    } else if tokio::time::timeout(wait, response).await.is_err() {
                        return Err(format!(
                            "the response to request {id} did not end after its reply"
                        ));
                    }
                }
                while let Ok(received) = http.received.try_recv() {
                    self.seen.push(received?);
                }
                if let Some(session) = &http.session {
                    let end = http
                        .client
                        .delete(&http.url)
                        .header(SESSION, session)
                        .send();
                    // The answer is ignored, as a host ignores it.
                    let _ = tokio::time::timeout(Duration::from_secs(2), end).await;
                }
                Ok(())
            }
        }
    }
}

impl Http {
    /// Send `message` as one `POST`. A request's response is read on a
    /// task of its own; anything else must be taken with a `2xx` before
    /// this returns, so that messages arrive in the order they were sent.
    async fn post(&mut self, message: Value) -> Result<(), String> {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id").filter(|id| !id.is_null()).cloned();
        let mut request = self
            .client
            .post(&self.url)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, application/x-ndjson");
        if let Some(session) = &self.session {
            request = request.header(SESSION, session);
        }
        let request = request.body(message.to_string());
        let what = match method {
            Some(method) => format!("`{method}`"),
            None => "a reply".to_string(),
        };
        let (Some(id), Some(method)) = (id, method) else {
            let answer = tokio::time::timeout(WAIT, request.send())
                .await
                .map_err(|_| format!("{what} was not taken in time"))?
                .map_err(|e| format!("{what} could not be sent: {}", e.without_url()))?;
            return if answer.status().is_success() {
                Ok(())
            } else {
                Err(format!("{what} was answered HTTP {}", answer.status()))
            };
        };
        let reader = Reader {
            id: id.clone(),
            replied: self.replied.clone(),
            given_up: self.given_up.clone(),
            to: self.from_responses.clone(),
        };
        let task = if method == "initialize" {
            // What follows needs the session it may name.
            let response = tokio::time::timeout(WAIT, request.send())
                .await
                .map_err(|_| "`initialize` was not answered in time".to_string())?
                .map_err(|e| format!("`initialize` could not be sent: {}", e.without_url()))?;
            if let Some(session) = response.headers().get(SESSION) {
                let session = session
                    .to_str()
                    .ok()
                    .filter(|session| session.len() <= 256)
                    .ok_or("the session id is not visible ASCII of at most 256 characters")?;
                self.session = Some(session.to_string());
            }
            tokio::spawn(reader.read(response))
        } else {
            tokio::spawn(async move {
                match request.send().await {
                    Ok(response) => reader.read(response).await,
                    Err(e) => {
                        let why = format!(
                            "request {} could not be sent: {}",
                            reader.id,
                            e.without_url()
                        );
                        if !reader.given_up.lock().unwrap().contains(&reader.id) {
                            let _ = reader.to.send(Err(why));
                        }
                    }
                }
            })
        };
        self.open.push((id, task));
        Ok(())
    }

    fn is_open(&self, id: &Value) -> bool {
        self.open.iter().any(|(open, _)| open == id)
    }

    /// Stop reading the response to request `id`, which closes its
    /// connection.
    fn hang_up(&mut self, id: &Value) {
        self.open.retain(|(open, response)| {
            if open == id {
                response.abort();
            }
            open != id
        });
    }
}

/// Reads the response to one request.
struct Reader {
    id: Value,
    replied: Arc<Mutex<Vec<Value>>>,
    given_up: Arc<Mutex<Vec<Value>>>,
    to: mpsc::UnboundedSender<Received>,
}

impl Reader {
    async fn read(self, response: reqwest::Response) {
        if let Err(why) = self.messages(response).await {
            if self.given_up.lock().unwrap().contains(&self.id) {
                return;
            }
            let _ = self
                .to
                .send(Err(format!("the response to request {}: {why}", self.id)));
        }
    }

    async fn messages(&self, mut response: reqwest::Response) -> Result<(), String> {
        let status = response.status();
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        let kind = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let streamed = kind.starts_with("application/x-ndjson");
        if !streamed && !kind.starts_with("application/json") {
            return Err(format!(
                "its content type is `{kind}`, neither application/json nor application/x-ndjson"
            ));
        }
        let mut replied = false;
        let mut pending: Vec<u8> = Vec::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|e| format!("could not be read: {}", e.without_url()))?;
            let ended = chunk.is_none();
            pending.extend_from_slice(&chunk.unwrap_or_default());
            // A streamed body is lines; any other is one message.
            if streamed {
                while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = pending.drain(..=end).collect();
                    self.message(&line, streamed, &mut replied)?;
                }
            }
            if ended {
                self.message(&pending, streamed, &mut replied)?;
                return if replied {
                    Ok(())
                } else {
                    Err("it ended without the reply".into())
                };
            }
        }
    }

    fn message(&self, line: &[u8], streamed: bool, replied: &mut bool) -> Result<(), String> {
        let line = String::from_utf8_lossy(line);
        if line.trim().is_empty() {
            return Ok(());
        }
        let message = message_of(line.trim_end_matches('\n'))?;
        if *replied {
            return Err(format!("a message after the reply: {message}"));
        }
        let own = message.get("id").filter(|id| !id.is_null());
        if message.get("method").is_none() && own.is_some() {
            if own != Some(&self.id) {
                return Err(format!("a reply to another request: {message}"));
            }
            *replied = true;
            self.replied.lock().unwrap().push(self.id.clone());
        } else if !streamed {
            return Err(format!(
                "an application/json body that is not the reply: {message}"
            ));
        }
        let _ = self.to.send(Ok(message));
        Ok(())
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

/// Start the plugin's server and read where it listens.
async fn serve(mut command: Command) -> Result<(Child, String), String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|e| format!("the plugin's server could not be started: {e}"))?;
    let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
    let first = match tokio::time::timeout(WAIT, lines.next_line()).await {
        Err(_) => return Err("the server did not say where it listens in time".into()),
        Ok(Err(e)) => return Err(format!("the server's output could not be read: {e}")),
        Ok(Ok(None)) => return Err("the server ended without saying where it listens".into()),
        Ok(Ok(Some(line))) => line.trim().to_string(),
    };
    let url = if first.parse::<u16>().is_ok() {
        format!("http://127.0.0.1:{first}/")
    } else if first.starts_with("http://") || first.starts_with("https://") {
        first
    } else {
        return Err(format!(
            "the server's first line is neither a port nor a URL: {first}"
        ));
    };
    // Whatever else it prints is read, so it never waits on a full pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    Ok((child, url))
}

async fn run_case(
    case: &Value,
    initialize: &Value,
    mut command: Command,
    http: bool,
) -> Result<(), String> {
    let (child, wire) = if http {
        let (child, url) = serve(command).await?;
        let (from_responses, received) = mpsc::unbounded_channel();
        let wire = Wire::Http(Http {
            client: reqwest::Client::new(),
            url,
            session: None,
            received,
            from_responses,
            open: Vec::new(),
            replied: Arc::default(),
            given_up: Arc::default(),
        });
        (child, wire)
    } else {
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
        let lines = BufReader::new(stdout).lines();
        (child, Wire::Stdio { stdin, lines })
    };
    let mut session = Session {
        child,
        wire,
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
        let Wire::Stdio { stdin, .. } = &mut session.wire else {
            return Err("a plugin's input can only be closed over stdio".into());
        };
        *stdin = None;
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

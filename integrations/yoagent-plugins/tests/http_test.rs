//! Plugins on the HTTP carrier: the Node and Python SDKs' servers through a
//! real agent loop with a scripted model, and scripted servers for the ways
//! a URL can misbehave. Needs `node` and `python3`.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use yoagent::*;
use yoagent_plugins::{
    Hook, HostCall, HostError, HostFunction, HttpOptions, Plugin, PluginError, PluginOptions,
};

const RUNTIMES: [&str; 2] = ["node", "python3"];

/// The conformance plugin served over HTTP by its SDK. Dropping the server
/// ends its process.
struct Served {
    url: String,
    _process: tokio::process::Child,
}

async fn serve(runtime: &str) -> Served {
    let mut command = conformance_plugin(runtime);
    command
        .arg("--http")
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut process = command.spawn().expect("the server starts");
    let mut lines = BufReader::new(process.stdout.take().unwrap()).lines();
    let port = tokio::time::timeout(Duration::from_secs(20), lines.next_line())
        .await
        .expect("the server says its port in time")
        .expect("readable")
        .expect("a line");
    Served {
        url: format!("http://127.0.0.1:{}/plugin", port.trim()),
        _process: process,
    }
}

#[tokio::test]
async fn a_plugin_at_a_url_says_what_it_is() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let served = serve(runtime).await;
        let plugin = Plugin::connect_http(&served.url).await.expect("connects");
        let info = plugin.info();
        assert_eq!(info.name(), "conformance");
        assert_eq!(info.hooks().len(), 7, "{runtime}");
        assert!(info.hooks().contains(&Hook::Event));
        assert!(info.filters_tool_output());
        assert_eq!(info.tools().len(), 6, "{runtime}");
        assert!(plugin.exited().is_none());
    }
}

/// The same run as on the process carrier: tools, policy, output filter,
/// the verifier's extra turn, and events arriving.
#[tokio::test]
async fn a_plugin_at_a_url_serves_a_whole_run() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let served = serve(runtime).await;
        let plugin = Plugin::connect_http(&served.url).await.expect("connects");
        let (agent, requests) = scripted(vec![
            call("echo", json!({"text": "hello"})),
            call("own_echo", json!({"text": "kept", "rewrite": true})),
            call("own_echo", json!({"text": "never run", "deny": true})),
            call("own_echo", json!({"text": "the secret is out"})),
            call("refuse", json!({})),
            text("unfinished"),
            call("seen", json!({"wait_for_events": 5})),
            text("all of it"),
        ]);
        let mut agent = agent.with_extension(plugin.clone());
        let events = run(&mut agent, "go").await;
        let results = tool_results(&events);
        assert_eq!(
            results[..5],
            [
                ("hello".to_string(), false),
                ("(no text)".to_string(), false),
                ("Tool call denied: denied".to_string(), true),
                ("the [redacted] is out".to_string(), false),
                ("refused".to_string(), true),
            ],
            "{runtime}"
        );
        let seen: Value = serde_json::from_str(&results[5].0).expect("the counts");
        assert!(seen["events"].as_u64() >= Some(5), "{runtime}: {seen}");
        assert_eq!(seen["runs_started"], 1, "{runtime}: {seen}");
        assert_eq!(final_assistant(&events).0, StopReason::Stop, "{runtime}");
        // The note reached the model, and the verifier asked for one turn.
        let requests = requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 8, "{runtime}");
        assert!(
            user_texts(&requests[0])
                .iter()
                .any(|t| t.contains("model:")),
            "{runtime}: {:?}",
            user_texts(&requests[0])
        );
        plugin.close(Duration::from_secs(2)).await;
        assert_eq!(
            plugin.exited().as_deref(),
            Some("it was closed by the host"),
            "{runtime}"
        );
    }
}

/// The host gives up on a tool call: the plugin's tool is told.
#[tokio::test]
async fn giving_up_on_a_request_reaches_the_plugin() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let served = serve(runtime).await;
        let plugin = Plugin::connect_http(&served.url)
            .await
            .expect("connects")
            .with_tool_timeout(Some(Duration::from_millis(300)));
        let (agent, _) = scripted(vec![
            call("wait", json!({})),
            call("seen", json!({"wait_for_cancelled": 1})),
            text("done"),
        ]);
        let mut agent = agent.with_extension(plugin.with_timeout_for(Hook::BeforeTool, None));
        let events = tokio::time::timeout(Duration::from_secs(30), run(&mut agent, "go"))
            .await
            .expect("the cancel arrived, so `seen` answered");
        let results = tool_results(&events);
        assert!(results[0].1, "{runtime}: {results:?}");
        assert!(
            results[0].0.contains("no answer within"),
            "{runtime}: {results:?}"
        );
        assert!(!results[1].1, "{runtime}: {results:?}");
    }
}

#[derive(Clone)]
struct Echo {
    calls: Arc<Mutex<Vec<(String, String)>>>,
    never: bool,
    dropped: Arc<AtomicBool>,
}

impl Echo {
    fn new(never: bool) -> Self {
        Self {
            calls: Default::default(),
            never,
            dropped: Default::default(),
        }
    }
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl HostFunction for Echo {
    async fn call(&self, call: HostCall<'_>) -> Result<Value, HostError> {
        self.calls
            .lock()
            .unwrap()
            .push((call.name.to_string(), call.plugin.to_string()));
        if self.never {
            let _dropped = SetOnDrop(self.dropped.clone());
            std::future::pending::<()>().await;
        }
        let text = call.arguments["text"].as_str().unwrap_or_default();
        Ok(json!({"text": text.to_uppercase()}))
    }
}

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

/// A plugin at a URL calls a host function while it answers: the call
/// comes on the response's stream and its answer goes back as a `POST`.
#[tokio::test]
async fn a_plugin_at_a_url_calls_a_host_function() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let served = serve(runtime).await;
        let echo = Echo::new(false);
        let options = PluginOptions::new().host_function("echo", echo.clone());
        let plugin = Plugin::connect_http_with(&served.url, HttpOptions::new(), options)
            .await
            .expect("connects");
        assert_eq!(
            ask_host(plugin).await,
            ("HELLO".to_string(), false),
            "{runtime}"
        );
        assert_eq!(
            *echo.calls.lock().unwrap(),
            [("echo".to_string(), "conformance".to_string())],
            "{runtime}"
        );

        // Not granted: an error the plugin gets.
        let plugin = Plugin::connect_http(&served.url).await.expect("connects");
        let (said, is_error) = ask_host(plugin).await;
        assert!(is_error && said.starts_with("-32602"), "{runtime}: {said}");
    }
}

/// A host call ends with the request whose response carried it.
#[tokio::test]
async fn a_host_call_over_http_ends_with_its_request() {
    for runtime in RUNTIMES {
        if !have(runtime) {
            continue;
        }
        let served = serve(runtime).await;
        let echo = Echo::new(true);
        let options = PluginOptions::new().host_function("echo", echo.clone());
        let plugin = Plugin::connect_http_with(&served.url, HttpOptions::new(), options)
            .await
            .expect("connects")
            .with_tool_timeout(Some(Duration::from_millis(500)));
        let (said, is_error) = ask_host(plugin).await;
        assert!(
            is_error && said.contains("no answer within"),
            "{runtime}: {said}"
        );
        let mut dropped = false;
        for _ in 0..100 {
            dropped = echo.dropped.load(Ordering::SeqCst);
            if dropped {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(dropped, "{runtime}: the host function ran on");
    }
}

// ---------------------------------------------------------------------
// Scripted servers.

/// One request as a scripted server sees it.
struct Asked {
    method: String,
    /// The header lines, lower-cased.
    headers: String,
    body: Value,
}

impl Asked {
    fn header(&self, name: &str) -> Option<String> {
        self.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name).then(|| value.trim().to_string())
        })
    }
}

/// What a scripted server answers: status, extra header lines, body.
struct Answer(u16, Vec<String>, String);

fn reply(asked: &Asked, result: Value) -> Answer {
    Answer(
        200,
        vec!["content-type: application/json".into()],
        json!({"jsonrpc": "2.0", "id": asked.body["id"], "result": result}).to_string(),
    )
}

fn policy() -> Value {
    json!({"protocol": 1, "name": "scripted", "hooks": ["before_tool"]})
}

/// A server answering each request with `answer`; returns its origin.
async fn scripted_server(
    answer: impl Fn(&Asked) -> Answer + Send + Sync + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let answer = answer.clone();
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut buffer = [0u8; 4096];
                let (head_end, length) = loop {
                    let Ok(n) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&buffer[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (end, length);
                    }
                };
                while bytes.len() < head_end + 4 + length {
                    let Ok(n) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&buffer[..n]);
                }
                let head = String::from_utf8_lossy(&bytes[..head_end]).to_string();
                let asked = Asked {
                    method: head.split(' ').next().unwrap_or_default().to_string(),
                    headers: head.to_lowercase(),
                    body: serde_json::from_slice(&bytes[head_end + 4..]).unwrap_or(Value::Null),
                };
                let Answer(status, headers, body) = answer(&asked);
                let mut response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n",
                    body.len()
                );
                for header in headers {
                    response.push_str(&header);
                    response.push_str("\r\n");
                }
                response.push_str("\r\n");
                response.push_str(&body);
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (origin, task)
}

/// One run in which the model calls `own_echo` once: its result.
async fn judged(plugin: Plugin) -> (String, bool) {
    let (agent, _) = scripted(vec![call("own_echo", json!({"text": "hi"})), text("done")]);
    let mut agent = agent.with_extension(plugin);
    let events = run(&mut agent, "go").await;
    let results = tool_results(&events);
    assert_eq!(results.len(), 1, "{results:?}");
    results.into_iter().next().unwrap()
}

/// The error of something that must not have worked.
fn refused<T>(outcome: Result<T, PluginError>) -> PluginError {
    match outcome {
        Err(error) => error,
        Ok(_) => panic!("it was taken"),
    }
}

/// A method a scripted server was asked, and the session named with it.
type Seen = (String, Option<String>);

const TOKEN: &str = "tok-0123456789abcdef";
const PATH_KEY: &str = "key-fedcba9876543210";

/// The host's headers go with every request, and a server quoting them, or
/// the URL's key, back does not get them into a tool result.
#[tokio::test]
async fn credentials_are_sent_and_never_quoted_back() {
    let authorized = Arc::new(AtomicUsize::new(0));
    let seen = authorized.clone();
    let (origin, _server) = scripted_server(move |asked| {
        if asked.header("authorization").as_deref() == Some(&format!("bearer {TOKEN}")) {
            seen.fetch_add(1, Ordering::SeqCst);
        }
        if asked.body["method"] == "initialize" {
            return reply(asked, policy());
        }
        Answer(
            500,
            vec![],
            format!("cannot POST /hooks/{PATH_KEY} with Bearer {TOKEN}"),
        )
    })
    .await;
    let http = HttpOptions::new()
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .expect("a header");
    let plugin = Plugin::connect_http_with(
        &format!("{origin}/hooks/{PATH_KEY}"),
        http,
        PluginOptions::new(),
    )
    .await
    .expect("connects");
    let (said, is_error) = judged(plugin.clone()).await;
    assert!(is_error, "a policy that cannot answer denies: {said}");
    assert!(said.contains("HTTP 500"), "{said}");
    assert!(said.contains("[redacted]"), "{said}");
    assert!(!said.contains(TOKEN) && !said.contains(PATH_KEY), "{said}");
    // The header lines were lower-cased by the test server.
    assert_eq!(authorized.load(Ordering::SeqCst), 2);
    assert_eq!(plugin.exited(), None, "a failed request is not the end");
}

/// A plugin's own error text, and a long error page, are quoted with the
/// credentials replaced: a gateway in front of a plugin answers these.
#[tokio::test]
async fn an_error_reply_and_a_long_error_page_are_redacted_too() {
    let (origin, _server) = scripted_server(|asked| {
        if asked.body["method"] == "initialize" {
            return reply(asked, policy());
        }
        Answer(
            200,
            vec!["content-type: application/json".into()],
            json!({"jsonrpc": "2.0", "id": asked.body["id"], "error": {
                "code": -32000, "message": format!("upstream refused Bearer {TOKEN}")
            }})
            .to_string(),
        )
    })
    .await;
    let http = HttpOptions::new()
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .expect("a header");
    let plugin = Plugin::connect_http_with(&origin, http, PluginOptions::new())
        .await
        .expect("connects");
    let (said, is_error) = judged(plugin).await;
    assert!(is_error, "{said}");
    assert!(said.contains("upstream refused"), "{said}");
    assert!(!said.contains(TOKEN), "{said}");

    let (origin, _server) = scripted_server(|asked| {
        if asked.body["method"] == "initialize" {
            return reply(asked, policy());
        }
        Answer(502, vec![], format!("bad gateway {}", "x".repeat(8000)))
    })
    .await;
    let plugin = Plugin::connect_http(&origin).await.expect("connects");
    let (said, is_error) = judged(plugin).await;
    assert!(is_error, "{said}");
    assert!(
        said.contains("HTTP 502") && said.contains("bad gateway"),
        "{said}"
    );
}

/// An `initialize` that comes to nothing still ends the session the server
/// started for it.
#[tokio::test]
async fn a_failed_start_ends_the_session_it_was_given() {
    let ended = Arc::new(AtomicUsize::new(0));
    let count = ended.clone();
    let (origin, _server) = scripted_server(move |asked| {
        if asked.method == "DELETE" {
            if asked.header("yoagent-plugin-session").as_deref() == Some("s-9") {
                count.fetch_add(1, Ordering::SeqCst);
            }
            return Answer(204, vec![], String::new());
        }
        // Not a usable answer: `hooks` is missing.
        let mut answer = reply(asked, json!({"protocol": 1, "name": "half"}));
        answer.1.push("yoagent-plugin-session: s-9".into());
        answer
    })
    .await;
    let error = refused(Plugin::connect_http(&origin).await);
    assert!(matches!(error, PluginError::Invalid(_)), "{error}");
    assert_eq!(ended.load(Ordering::SeqCst), 1);
}

/// A redirect to another origin is refused: the request, with its headers,
/// does not go there.
#[tokio::test]
async fn a_redirect_to_another_origin_is_not_followed() {
    let elsewhere_asked = Arc::new(AtomicUsize::new(0));
    let count = elsewhere_asked.clone();
    let (elsewhere, _other) = scripted_server(move |asked| {
        count.fetch_add(1, Ordering::SeqCst);
        reply(asked, policy())
    })
    .await;
    let (origin, _server) = scripted_server(move |_| {
        Answer(
            307,
            vec![format!("location: {elsewhere}/taken")],
            String::new(),
        )
    })
    .await;
    let error = refused(Plugin::connect_http(&format!("{origin}/hooks/{PATH_KEY}")).await);
    let PluginError::NoAnswer(why) = &error else {
        panic!("{error:?}");
    };
    assert!(why.contains("redirected"), "{why}");
    assert!(!why.contains(PATH_KEY) && !why.contains("taken"), "{why}");
    assert_eq!(elsewhere_asked.load(Ordering::SeqCst), 0);
}

/// A session the server names is sent back with every later message, ended
/// with a `DELETE`, and a server that forgot it makes the plugin gone.
#[tokio::test]
async fn a_session_is_kept_ended_and_its_loss_noticed() {
    let log: Arc<Mutex<Vec<Seen>>> = Default::default();
    let forget = Arc::new(AtomicBool::new(false));
    let (seen, forgotten) = (log.clone(), forget.clone());
    let (origin, _server) = scripted_server(move |asked| {
        let method = match asked.method.as_str() {
            "DELETE" => "DELETE".to_string(),
            _ => asked.body["method"].as_str().unwrap_or("?").to_string(),
        };
        seen.lock()
            .unwrap()
            .push((method.clone(), asked.header("yoagent-plugin-session")));
        if method == "initialize" {
            let mut answer = reply(asked, policy());
            answer.1.push("yoagent-plugin-session: s-1".into());
            return answer;
        }
        if forgotten.load(Ordering::SeqCst) {
            return Answer(404, vec![], String::new());
        }
        reply(asked, json!({"decision": "allow"}))
    })
    .await;

    let plugin = Plugin::connect_http(&origin).await.expect("connects");
    assert_eq!(judged(plugin.clone()).await, ("hi".to_string(), false));
    plugin.close(Duration::from_secs(2)).await;
    let asked = log.lock().unwrap().clone();
    let session = Some("s-1".to_string());
    assert_eq!(
        asked,
        [
            ("initialize".to_string(), None),
            ("before_tool".to_string(), session.clone()),
            ("DELETE".to_string(), session.clone()),
        ]
    );

    let plugin = Plugin::connect_http(&origin).await.expect("connects");
    forget.store(true, Ordering::SeqCst);
    let (said, is_error) = judged(plugin.clone()).await;
    assert!(is_error, "{said}");
    assert_eq!(
        plugin.exited().as_deref(),
        Some("it no longer knows this session (HTTP 404)")
    );
}

/// Whatever a URL answers that is not the reply, a policy there denies.
#[tokio::test]
async fn a_url_that_cannot_answer_denies() {
    type Way = (&'static str, fn(&Asked) -> Answer);
    let ways: [Way; 5] = [
        ("answers another id", |asked| {
            Answer(
                200,
                vec!["content-type: application/json".into()],
                json!({"jsonrpc": "2.0", "id": asked.body["id"].as_u64().unwrap() + 1, "result": {"decision": "allow"}})
                    .to_string(),
            )
        }),
        ("answers a page", |_| {
            Answer(
                200,
                vec!["content-type: text/html".into()],
                "<p>allow</p>".into(),
            )
        }),
        ("streams no reply", |_| {
            Answer(
                200,
                vec!["content-type: application/x-ndjson".into()],
                "{\"jsonrpc\":\"2.0\",\"method\":\"log\",\"params\":{\"level\":\"info\",\"message\":\"hm\"}}\n".into(),
            )
        }),
        ("answers nonsense", |asked| {
            reply(asked, json!({"decision": "perhaps"}))
        }),
        ("answers an error", |asked| {
            Answer(
                200,
                vec!["content-type: application/json".into()],
                json!({"jsonrpc": "2.0", "id": asked.body["id"], "error": {"code": -32000, "message": "no"}})
                    .to_string(),
            )
        }),
    ];
    for (how, then) in ways {
        let (origin, _server) = scripted_server(move |asked| {
            if asked.body["method"] == "initialize" {
                reply(asked, policy())
            } else {
                then(asked)
            }
        })
        .await;
        let plugin = Plugin::connect_http(&origin).await.expect("connects");
        let (said, is_error) = judged(plugin).await;
        assert!(is_error, "{how}: the call ran ({said})");
        assert!(said.contains("could not judge this call"), "{how}: {said}");
    }
}

/// Nothing listening, and a URL that is none: no plugin, and no URL in the
/// error.
#[tokio::test]
async fn an_unreachable_or_unusable_url_is_no_plugin() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let error = refused(Plugin::connect_http(&format!("{origin}/hooks/{PATH_KEY}")).await);
    let text = error.to_string();
    assert!(matches!(error, PluginError::NoAnswer(_)), "{text}");
    assert!(text.contains(&origin) && !text.contains(PATH_KEY), "{text}");

    for url in ["ftp://example.com/x", "not a url", "/relative"] {
        let error = refused(Plugin::connect_http(url).await);
        assert!(matches!(error, PluginError::Spawn(_)), "{url}: {error}");
    }
    for (name, value) in [
        ("content-type", "text/plain"),
        ("Yoagent-Plugin-Session", "mine"),
        ("bad name", "x"),
        ("x-key", "line\nbreak"),
    ] {
        let error = refused(HttpOptions::new().header(name, value));
        assert!(!error.to_string().contains(value), "{error}");
    }
}

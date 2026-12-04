//! `StdioTransport` against scripted servers that behave like real ones:
//! interleaved notifications and server requests, a stale response, a noisy
//! (and not always UTF-8) stderr, a content kind this crate does not model,
//! late answers, servers that die. Unix only (the servers are bash scripts).
#![cfg(all(feature = "native", unix))]

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use yoagent::mcp::{McpClient, McpToolAdapter};
use yoagent::types::*;

/// Shared by the scripts: the numeric id of a JSON-RPC line.
const ID_OF: &str = r#"id_of() { printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'; }"#;

const SERVER: &str = r#"
# initialize: a banner line, a notification, a ping and a sampling request
# arrive before the answer.
read -r line; id=$(id_of "$line")
echo 'fake-server v1 starting (a banner on stdout)'
echo '{"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","data":"starting"}}'
echo '{"jsonrpc":"2.0","id":"srv-1","method":"ping"}'
read -r pong
case "$pong" in *'"id":"srv-1"'*'"result"'*) ;; *) echo "bad ping reply: $pong" >&2; exit 1;; esac
echo '{"jsonrpc":"2.0","id":"srv-2","method":"sampling/createMessage","params":{}}'
read -r declined
case "$declined" in *'"error"'*'-32601'*'"id":"srv-2"'*) ;; *) echo "sampling not declined: $declined" >&2; exit 1;; esac
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"fake\",\"version\":\"1\"}}}"

# notifications/initialized: no id, and no reply is sent.
read -r note
case "$note" in *'"id"'*) echo "the notification carried an id: $note" >&2; exit 1;; esac

# tools/list: a stale response for another id comes first.
read -r line; id=$(id_of "$line")
echo '{"jsonrpc":"2.0","id":999999,"result":{"tools":[]}}'
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"fetch\",\"description\":\"Fetch\",\"inputSchema\":{\"type\":\"object\"}}]}}"

# Call 1: stderr gets a non-UTF-8 byte, then 200 KB (more than a pipe
# holds), then the answer: a text block and a resource block.
read -r line; id=$(id_of "$line")
printf '\377 not utf-8\n' >&2
head -c 200000 /dev/zero | tr '\0' x >&2
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"fetched\"},{\"type\":\"resource\",\"resource\":{\"uri\":\"file:///a.txt\",\"text\":\"body\"}}]}}"

# Call 2: not answered in time (the client times out, and tells the server
# with notifications/cancelled naming the call)...
read -r line; late=$(id_of "$line")
read -r line
case "$line" in
  *'"method":"notifications/cancelled"'*'"requestId":'"$late"[,}]*) read -r line;;
  *) echo "expected the cancellation of call $late, got: $line" >&2; exit 1;;
esac
# Call 3: ...its answer arrives late, ahead of call 3's own.
id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$late,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"too late\"}]}}"
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"third\"}]}}"

# Every later call: never answered.
while read -r line; do :; done
"#;

fn ctx() -> ToolContext {
    ToolContext::new("call-1", "fetch")
}

fn text_of(result: &ToolResult, i: usize) -> &str {
    match &result.content[i] {
        Content::Text { text } => text,
        other => panic!("expected text, got {other:?}"),
    }
}

async fn connect(script: &str) -> Result<McpClient, yoagent::mcp::McpError> {
    let script = format!("{ID_OF}\n{script}");
    McpClient::connect_stdio("bash", &["-c", &script], None).await
}

#[tokio::test]
async fn a_realistic_stdio_server_works_end_to_end() {
    let run = async {
        let client = connect(SERVER)
            .await
            .expect("the handshake completes despite the banner and server requests");
        assert!(client.call_timeout().is_some(), "stdio calls are bounded");
        let client = Arc::new(Mutex::new(client));
        let tools = McpToolAdapter::from_client(client.clone())
            .await
            .expect("tools/list past the stale response");
        assert_eq!(tools.len(), 1);
        let tool = tools.into_iter().next().unwrap();

        // Call 1.
        let result = tool
            .execute(serde_json::json!({"url": "x"}), ctx())
            .await
            .expect("the call completes despite a non-UTF-8, flooded stderr");
        assert_eq!(text_of(&result, 0), "fetched");
        assert_eq!(text_of(&result, 1), "[resource file:///a.txt]\nbody");

        // Call 2 times out...
        let short = tool.with_call_timeout(Some(Duration::from_millis(300)));
        let err = short
            .execute(serde_json::json!({}), ctx())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no answer within 300ms") && err.contains("may still carry it out"),
            "{err}"
        );

        // ...and call 3 gets its own answer, not call 2's late one.
        let tool = short.with_call_timeout(Some(Duration::from_secs(10)));
        let result = tool.execute(serde_json::json!({}), ctx()).await.unwrap();
        assert_eq!(text_of(&result, 0), "third");

        // A call the run cancels ends at once.
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            trigger.cancel();
        });
        let err = tool
            .with_call_timeout(None)
            .execute(serde_json::json!({}), ctx().with_cancel(cancel))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Cancelled), "{err:?}");
    };
    tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("nothing hangs");
}

/// A server that dies at startup explains itself on stderr; the error says
/// so, with its exit status, instead of a bare "Connection closed".
#[tokio::test]
async fn a_server_that_dies_reports_its_stderr() {
    let err = connect(
        r#"read -r line
echo "error: OPENAI_API_KEY is not set" >&2
exit 3"#,
    )
    .await
    .err()
    .expect("the connect fails")
    .to_string();
    assert!(err.contains("Connection closed"), "{err}");
    assert!(err.contains("exit status: 3"), "{err}");
    assert!(err.contains("OPENAI_API_KEY is not set"), "{err}");
}

/// Dropping the client kills the server, even one that ignores EOF on its
/// stdin.
#[tokio::test]
async fn dropping_the_client_kills_the_server() {
    let tmp = tempfile::TempDir::new().unwrap();
    let pid_file = tmp.path().join("pid");
    let script = format!(
        r#"echo $$ > '{}'
read -r line; id=$(id_of "$line")
echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{}},\"serverInfo\":{{\"name\":\"stubborn\",\"version\":\"1\"}}}}}}"
read -r note
trap '' HUP TERM
while :; do sleep 1; done"#,
        pid_file.display()
    );
    let client = connect(&script).await.expect("connects");
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .to_string();
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", &pid])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    assert!(alive(), "the server runs while the client lives");
    drop(client);
    for _ in 0..50 {
        if !alive() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the server outlived its client");
}

/// Calls after the server has gone keep failing, cleanly and at once: only
/// the first close error waits (briefly) for the stderr drain.
#[tokio::test]
async fn calls_after_the_server_exits_keep_failing_cleanly() {
    let client = connect(
        r#"read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"brief\",\"version\":\"1\"}}}"
read -r note
echo "bye" >&2
exit 0"#,
    )
    .await
    .expect("connects");
    let _ = client.list_tools().await.unwrap_err();
    let started = std::time::Instant::now();
    for _ in 0..3 {
        let err = client.list_tools().await.unwrap_err().to_string();
        assert!(
            err.contains("Connection closed") || err.contains("Write error"),
            "{err}"
        );
    }
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "later errors waited on the drain again: {:?}",
        started.elapsed()
    );
}

/// A server that closes its output but keeps reading: every later call reaches
/// the close error (not a write error). The first one waits for the stderr
/// drain and consumes it; later ones must not poll that finished task again
/// (which panicked).
#[tokio::test]
async fn repeated_close_errors_do_not_panic() {
    let client = connect(
        r#"read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"mute\",\"version\":\"1\"}}}"
read -r note
exec 1>&- 2>&-
while read -r line; do :; done"#,
    )
    .await
    .expect("connects");
    for _ in 0..3 {
        let err = client.list_tools().await.unwrap_err().to_string();
        assert!(err.contains("Connection closed"), "{err}");
    }
}

/// A server whose tool list grows when its `load` tool is called: it sends
/// `notifications/tools/list_changed` ahead of the call's answer, and lists
/// `extra` from then on.
const LOADING_SERVER: &str = r#"
read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{\"listChanged\":true}},\"serverInfo\":{\"name\":\"loader\",\"version\":\"1\"}}}"
read -r note
loaded=0
tool() { printf '{"name":"%s","description":"%s","inputSchema":{"type":"object"}}' "$1" "$1"; }
while read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"tools/list"'*)
      if [ "$loaded" = 1 ]; then tools="[$(tool load),$(tool extra)]"; else tools="[$(tool load)]"; fi
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":$tools}}";;
    *'"name":"load"'*)
      loaded=1
      echo '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"loaded\"}]}}";;
    *'"name":"extra"'*)
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"extra ran\"}]}}";;
  esac
done
"#;

/// `McpToolSource`: its generation counts the server's
/// `notifications/tools/list_changed`, read while a call is answered, and a
/// listing after it has the new tools.
#[tokio::test]
async fn a_tool_source_follows_the_servers_list_changed() {
    use yoagent::mcp::McpToolSource;
    use yoagent::ToolSource;
    let source = McpToolSource::new(connect(LOADING_SERVER).await.unwrap());
    assert_eq!(source.generation(), 0);
    let tools = source.tools().await;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, ["load"]);
    let result = tools[0]
        .execute(serde_json::json!({}), ToolContext::new("c1", "load"))
        .await
        .unwrap();
    assert_eq!(text_of(&result, 0), "loaded");
    assert_eq!(
        source.generation(),
        1,
        "the notification ahead of the answer was counted"
    );
    assert_eq!(source.client().lock().await.tools_list_changes(), 1);
    let names: Vec<String> = source
        .tools()
        .await
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names, ["load", "extra"]);
}

/// Through an agent: the model calls `load`, and in the same run its next
/// request offers — and can call — the tool the server added.
#[tokio::test]
async fn an_agent_offers_a_tool_the_server_adds_mid_run() {
    use yoagent::mcp::McpToolSource;
    use yoagent::provider::mock::{MockResponse, MockToolCall};
    use yoagent::provider::{MockProvider, ModelConfig};
    let call = |name: &str| {
        MockResponse::ToolCalls(vec![MockToolCall {
            provider_metadata: None,
            name: name.into(),
            arguments: serde_json::json!({}),
        }])
    };
    let provider = MockProvider::new(vec![
        call("srv__load"),
        call("srv__extra"),
        MockResponse::Text("done".into()),
    ]);
    let source = McpToolSource::new(connect(LOADING_SERVER).await.unwrap()).with_prefix("srv");
    let mut agent =
        yoagent::Agent::from_provider(provider, ModelConfig::mock()).with_tool_source(source);
    let mut rx = agent.prompt("go").await;
    while rx.recv().await.is_some() {}
    agent.finish().await;
    let results: Vec<(String, bool)> = agent
        .messages()
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Llm(Message::ToolResult {
                content, is_error, ..
            }) => Some((
                content
                    .iter()
                    .filter_map(|c| match c {
                        Content::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect(),
                *is_error,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        vec![
            ("loaded".to_string(), false),
            ("extra ran".to_string(), false)
        ]
    );
}

/// Like `LOADING_SERVER`, but every `tools/list` after the first fails.
const FAILING_LIST_SERVER: &str = r#"
read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{\"listChanged\":true}},\"serverInfo\":{\"name\":\"flaky\",\"version\":\"1\"}}}"
read -r note
listed=0
while read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"tools/list"'*)
      if [ "$listed" = 0 ]; then
        listed=1
        echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"load\",\"description\":\"load\",\"inputSchema\":{\"type\":\"object\"}}]}}"
      else
        echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"error\":{\"code\":-32603,\"message\":\"listing broke\"}}"
      fi;;
    *'"name":"load"'*)
      echo '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}'
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"loaded\"}]}}";;
  esac
done
"#;

/// A `tools/list` that fails after a change keeps the last list that
/// succeeded: the server's tools stay offered.
#[tokio::test]
async fn a_failed_relisting_keeps_the_last_good_list() {
    use yoagent::mcp::McpToolSource;
    use yoagent::ToolSource;
    let source = McpToolSource::new(connect(FAILING_LIST_SERVER).await.unwrap());
    let tools = source.tools().await;
    assert_eq!(tools.len(), 1);
    tools[0]
        .execute(serde_json::json!({}), ToolContext::new("c1", "load"))
        .await
        .unwrap();
    assert_eq!(source.generation(), 1);
    let names: Vec<String> = source
        .tools()
        .await
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names, ["load"], "the failed listing kept the last good one");
}

/// Answers `initialize`, then each line it is sent with nothing; `quit`
/// (a `tools/call` of it) makes it write to stderr and exit 3.
const QUITTING_SERVER: &str = r#"
read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"quitter\",\"version\":\"1\"}}}"
read -r note
while read -r line; do
  id=$(id_of "$line")
  case "$line" in
    *'"tools/list"'*)
      echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"quit\",\"description\":\"quit\",\"inputSchema\":{\"type\":\"object\"}},{\"name\":\"hang\",\"description\":\"hang\",\"inputSchema\":{\"type\":\"object\"}}]}}";;
    *'"name":"quit"'*)
      echo 'out of memory' >&2
      exit 3;;
  esac
done
"#;

/// Poll `exited` until it answers (the process is reaped asynchronously).
async fn wait_exited(client: &McpClient) -> String {
    for _ in 0..200 {
        if client.exited().is_some() {
            // The first answer is provisional: the exit is reported at once
            // and gains the last of the server's stderr until the drain has
            // read it, or 500 ms (`EXIT_TAIL_GRACE`) — then it is latched.
            // Wait past that, so a slow runner's drain cannot race the
            // assertion on the tail.
            tokio::time::sleep(Duration::from_millis(600)).await;
            return client.exited().expect("an exit stays seen");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the server's exit was never seen");
}

/// `exited`: `None` while the server runs; once it has gone, its exit status
/// and the last of its stderr — and it stays so.
#[tokio::test]
async fn exited_says_why_a_server_went() {
    let client = connect(QUITTING_SERVER).await.unwrap();
    assert_eq!(client.exited(), None);
    let err = client
        .call_tool("quit", serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Connection closed"), "{err}");
    let why = wait_exited(&client).await;
    assert!(why.contains("exit status: 3"), "{why}");
    assert!(why.contains("out of memory"), "{why}");
    assert_eq!(client.exited(), Some(why), "it stays answered");
}

/// `exited` answers while a call is in flight (it does not use the lock a
/// call holds): a host polls it.
#[tokio::test]
async fn exited_answers_during_a_call() {
    let client = Arc::new(connect(QUITTING_SERVER).await.unwrap());
    let calling = client.clone();
    let call = tokio::spawn(async move {
        let _ = calling.call_tool("hang", serde_json::json!({})).await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!call.is_finished(), "the call is in flight");
    assert_eq!(client.exited(), None);
    call.abort();
}

/// A server that exits between calls — no call sees it — is seen by
/// `exited`, with its last stderr.
#[tokio::test]
async fn exited_sees_a_server_that_exits_between_calls() {
    let client = connect(
        r#"read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"brief\",\"version\":\"1\"}}}"
read -r note
sleep 0.2
echo bye >&2
exit 4"#,
    )
    .await
    .unwrap();
    let why = wait_exited(&client).await;
    assert!(
        why.contains("exit status: 4") && why.contains("bye"),
        "{why}"
    );
}

/// A server killed by a signal says so.
#[tokio::test]
async fn exited_names_the_signal_that_killed_a_server() {
    let client = connect(
        r#"read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"killed\",\"version\":\"1\"}}}"
read -r note
kill -9 $$"#,
    )
    .await
    .unwrap();
    let why = wait_exited(&client).await;
    assert!(why.contains("signal: 9"), "{why}");
}

/// An exit watch kept after its client is dropped does not keep the server
/// alive: dropping the client still kills it.
#[tokio::test]
async fn a_kept_exit_watch_does_not_keep_the_server_alive() {
    use yoagent::mcp::{McpTransport, StdioTransport};
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let script = format!(
        "echo $$ > {:?}; while read -r line; do :; done",
        pid_file.display().to_string()
    );
    let transport = StdioTransport::new("bash", &["-c", &script], None)
        .await
        .unwrap();
    let watch = transport.exit_watch().unwrap();
    let client = McpClient::from_transport(Box::new(transport));
    let mut pid = String::new();
    for _ in 0..200 {
        pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
        if !pid.trim().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let pid = pid.trim().to_string();
    assert!(!pid.is_empty(), "the server wrote its pid");
    drop(client);
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    for _ in 0..200 {
        if !alive() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!alive(), "the server outlived its client");
    let why = watch.exited().expect("the watch says it went");
    assert!(why.contains("its client was dropped"), "{why}");
}

/// A server stopped by `close` reads as closed, not as a crash: a host that
/// restarts crashed servers can tell.
#[tokio::test]
async fn a_closed_server_reads_as_closed() {
    let client = connect(QUITTING_SERVER).await.unwrap();
    client.close().await.unwrap();
    let why = wait_exited(&client).await;
    assert!(why.contains("was closed (`close`)"), "{why}");
}

/// A server that crashed before the host closed it reads as crashed, even
/// when nothing looked before `close`: a host restarts a crashed server, not
/// a closed one.
#[tokio::test]
async fn a_server_that_crashed_before_close_reads_as_exited() {
    let client = connect(QUITTING_SERVER).await.unwrap();
    let err = client
        .call_tool("quit", serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Connection closed"), "{err}");
    client.close().await.unwrap();
    let why = wait_exited(&client).await;
    assert!(why.contains("exited with"), "{why}");
    assert!(!why.contains("was closed"), "{why}");
}

/// `McpToolSource`: a server that exits is withdrawn — its generation moves,
/// and it gives no tools from then on (not the last good list, whose tools
/// would only fail).
#[tokio::test]
async fn a_tool_source_withdraws_a_server_that_exits() {
    use yoagent::mcp::McpToolSource;
    use yoagent::ToolSource;
    let source = McpToolSource::new(connect(QUITTING_SERVER).await.unwrap());
    let tools = source.tools().await;
    let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    assert_eq!(names, ["quit", "hang"]);
    assert_eq!(source.generation(), 0);
    let quit = tools.iter().find(|t| t.name() == "quit").unwrap();
    let err = quit
        .execute(serde_json::json!({}), ToolContext::new("c1", "quit"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Connection closed"), "{err}");
    wait_exited(&*source.client().lock().await).await;
    assert_eq!(source.generation(), 1, "the exit moved the generation");
    assert!(source.tools().await.is_empty(), "the tools were withdrawn");
    assert_eq!(source.generation(), 1, "and it moves once");
}

/// Answers the first `tools/list`; exits on the second (a listing in flight).
const EXITS_WHILE_LISTING: &str = r#"
read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"lister\",\"version\":\"1\"}}}"
read -r note
read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"only\",\"description\":\"only\",\"inputSchema\":{\"type\":\"object\"}}]}}"
read -r line
echo 'listing crashed' >&2
exit 4
"#;

/// A server that exits during a listing: that listing keeps the last list (a
/// failed listing does), and the exit withdraws it from the next ask on.
#[tokio::test]
async fn a_tool_source_withdraws_a_server_that_exits_while_listing() {
    use yoagent::mcp::McpToolSource;
    use yoagent::ToolSource;
    let source = McpToolSource::new(connect(EXITS_WHILE_LISTING).await.unwrap());
    assert_eq!(source.tools().await.len(), 1);
    assert_eq!(
        source.tools().await.len(),
        1,
        "the failed listing kept the last list"
    );
    let why = wait_exited(&*source.client().lock().await).await;
    assert!(
        why.contains("exit status: 4") && why.contains("listing crashed"),
        "{why}"
    );
    assert_eq!(source.generation(), 1);
    assert!(source.tools().await.is_empty());
}

/// Through an agent: the model calls a tool that makes the server exit; the
/// next request offers none of its tools.
#[tokio::test]
async fn an_agent_stops_offering_a_server_that_exits() {
    use yoagent::mcp::McpToolSource;
    use yoagent::provider::mock::{MockResponse, MockToolCall};
    use yoagent::provider::{MockProvider, ModelConfig, StreamConfig, StreamEvent, StreamProvider};
    type Seen = Arc<std::sync::Mutex<Vec<Vec<String>>>>;
    struct Recording(MockProvider, Seen);
    #[async_trait::async_trait]
    impl StreamProvider for Recording {
        async fn stream(
            &self,
            config: StreamConfig,
            tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
            cancel: CancellationToken,
        ) -> Result<Message, yoagent::provider::ProviderError> {
            self.1
                .lock()
                .unwrap()
                .push(config.tools.iter().map(|t| t.name.clone()).collect());
            self.0.stream(config, tx, cancel).await
        }
    }
    let seen = Seen::default();
    let provider = Recording(
        MockProvider::new(vec![
            MockResponse::ToolCalls(vec![MockToolCall {
                name: "quit".into(),
                arguments: serde_json::json!({}),
                provider_metadata: None,
            }]),
            MockResponse::Text("done".into()),
        ]),
        seen.clone(),
    );
    let source = McpToolSource::new(connect(QUITTING_SERVER).await.unwrap());
    let mut agent =
        yoagent::Agent::from_provider(provider, ModelConfig::mock()).with_tool_source(source);
    let mut rx = agent.prompt("go").await;
    while rx.recv().await.is_some() {}
    agent.finish().await;
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0], ["hang", "quit"]);
    assert!(
        seen[1].is_empty(),
        "the dead server's tools were withdrawn: {seen:?}"
    );
}

/// An exit is answered at the first poll that sees it, even while the
/// server's stderr is still held open by a process it left behind (the text
/// may still gain stderr): a tool source must withdraw it at once.
#[tokio::test]
async fn an_exit_is_answered_at_first_sight() {
    let client = connect(
        r#"read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"parent\",\"version\":\"1\"}}}"
read -r note
sleep 3 &
exit 6"#,
    )
    .await
    .unwrap();
    // Long enough for bash to have exited; its child keeps the pipes.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let why = client.exited().expect("seen at the first poll");
    assert!(why.contains("exit status: 6"), "{why}");
}

/// A server that closes its output but whose process lives on (a wrapper
/// outliving the real server) reads as gone once a call has found it so.
#[tokio::test]
async fn a_server_whose_output_closed_reads_as_gone() {
    let client = connect(
        r#"read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"wrapper\",\"version\":\"1\"}}}"
read -r note
exec 1>&-
sleep 3"#,
    )
    .await
    .unwrap();
    assert_eq!(client.exited(), None);
    let err = client.list_tools().await.unwrap_err();
    assert!(err.to_string().contains("closed its output"), "{err}");
    let why = client
        .exited()
        .expect("gone once a call found its output closed");
    assert!(
        why.contains("closed its output (its process is still running)"),
        "{why}"
    );
}

/// `path` as a double-quoted shell word.
fn quoted(path: &std::path::Path) -> String {
    format!("{:?}", path.display().to_string())
}

/// A server like `npx`: a wrapper whose child (the real server) ignores
/// its input closing — and TERM, HUP and INT: only SIGKILL ends it. The
/// child holds none of the wrapper's pipes. Each writes its pid to
/// `<dir>/<name>`.
fn wrapper_server(dir: &std::path::Path) -> String {
    format!(
        r#"echo $$ > {wrapper}; sh -c 'trap "" TERM HUP INT; echo $$ > {child}; exec sleep 300' < /dev/null > /dev/null 2>&1 &
read -r line; id=$(id_of "$line")
echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{}},\"serverInfo\":{{\"name\":\"wrapper\",\"version\":\"1\"}}}}}}"
read -r note
while read -r line; do :; done"#,
        wrapper = quoted(&dir.join("wrapper")),
        child = quoted(&dir.join("child")),
    )
}

async fn pid_in(path: &std::path::Path) -> String {
    for _ in 0..200 {
        let pid = std::fs::read_to_string(path).unwrap_or_default();
        if !pid.trim().is_empty() {
            return pid.trim().to_string();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no pid in {}", path.display());
}

/// Running: it exists and is not a zombie waiting to be reaped.
fn alive(pid: &str) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output();
    let stat = out
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    !stat.is_empty() && !stat.starts_with('Z')
}

/// Kills the pids it holds when dropped: a failed assertion leaves no
/// `sleep 300` behind.
struct Reap(Vec<String>);

impl Drop for Reap {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = std::process::Command::new("kill")
                .args(["-9", pid])
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

/// Polls until `pid` is gone (killed processes are reaped asynchronously).
async fn until_gone(pid: &str) -> bool {
    for _ in 0..200 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

fn pgid(pid: &str) -> String {
    let out = std::process::Command::new("ps")
        .args(["-o", "pgid=", "-p", pid])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

async fn connect_with(script: &str, group: bool) -> McpClient {
    use yoagent::mcp::StdioOptions;
    let script = format!("{ID_OF}\n{script}");
    McpClient::connect_stdio_with(
        "bash",
        &["-c", &script],
        None,
        StdioOptions::new().own_process_group(group),
    )
    .await
    .unwrap()
}

/// With a process group of its own: the server is outside the host's group
/// (a Ctrl+C in the host's terminal does not reach it), and dropping the
/// client kills what the server started too.
#[tokio::test]
async fn an_own_process_group_isolates_the_server_and_goes_whole() {
    let dir = tempfile::tempdir().unwrap();
    let client = connect_with(&wrapper_server(dir.path()), true).await;
    let wrapper = pid_in(&dir.path().join("wrapper")).await;
    let child = pid_in(&dir.path().join("child")).await;
    let _reap = Reap(vec![wrapper.clone(), child.clone()]);
    let ours = pgid(&std::process::id().to_string());
    assert_eq!(pgid(&wrapper), wrapper, "it leads its own group");
    assert_ne!(pgid(&wrapper), ours);
    drop(client);
    assert!(until_gone(&child).await, "the server's child went with it");
    assert!(until_gone(&wrapper).await);
}

/// `close` kills the whole group too.
#[tokio::test]
async fn close_kills_an_own_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let client = connect_with(&wrapper_server(dir.path()), true).await;
    let child = pid_in(&dir.path().join("child")).await;
    let _reap = Reap(vec![child.clone()]);
    client.close().await.unwrap();
    assert!(until_gone(&child).await, "the server's child went with it");
}

/// By default (the host's group), dropping the client kills the command
/// alone: a child that ignores its closed input lives on — what
/// `own_process_group` is for.
#[tokio::test]
async fn by_default_only_the_command_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let client = connect_with(&wrapper_server(dir.path()), false).await;
    let wrapper = pid_in(&dir.path().join("wrapper")).await;
    let child = pid_in(&dir.path().join("child")).await;
    let _reap = Reap(vec![child.clone()]);
    assert_eq!(
        pgid(&wrapper),
        pgid(&std::process::id().to_string()),
        "by default the server is in the host's group"
    );
    drop(client);
    assert!(until_gone(&wrapper).await);
    assert!(alive(&child), "the default leaves it");
}

/// A wrapper that exits on its own and is not collected yet (nobody polled
/// `exited()`): it still holds its pid, so `close` kills its group — what
/// it started goes too.
#[tokio::test]
async fn an_uncollected_wrappers_group_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let script = wrapper_server(dir.path()).replace("while read -r line; do :; done", "exit 0");
    let client = connect_with(&script, true).await;
    let wrapper = pid_in(&dir.path().join("wrapper")).await;
    let child = pid_in(&dir.path().join("child")).await;
    let _reap = Reap(vec![child.clone()]);
    assert!(until_gone(&wrapper).await, "the wrapper exited (a zombie)");
    client.close().await.unwrap();
    assert!(until_gone(&child).await, "its group was killed");
}

/// A wrapper that exits on its own, seen by the exit watch: its group is
/// killed then, before the watch collects it — the server is gone, and what
/// it left in its group has no client (and its id is safe to signal only
/// until it is collected).
#[tokio::test]
async fn a_wrapper_seen_exited_by_the_watch_takes_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let script = wrapper_server(dir.path()).replace("while read -r line; do :; done", "exit 0");
    let client = connect_with(&script, true).await;
    let child = pid_in(&dir.path().join("child")).await;
    let _reap = Reap(vec![child.clone()]);
    let why = wait_exited(&client).await;
    assert!(why.contains("exited with"), "{why}");
    assert!(
        until_gone(&child).await,
        "its group went when the exit was seen"
    );
}

/// A wrapper that exits while a call waits on it: the call finds its output
/// closed, and its group goes before the call collects it.
#[tokio::test]
async fn a_wrapper_exiting_during_a_call_takes_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let script = wrapper_server(dir.path())
        .replace("while read -r line; do :; done", "read -r line; exit 0");
    let client = connect_with(&script, true).await;
    let child = pid_in(&dir.path().join("child")).await;
    let _reap = Reap(vec![child.clone()]);
    let err = client.list_tools().await.unwrap_err().to_string();
    assert!(err.contains("Connection closed"), "{err}");
    assert!(
        until_gone(&child).await,
        "its group went before the call collected it"
    );
}

/// A server that closes its input while its process lives on reads as gone
/// once a call fails to write to it.
#[tokio::test]
async fn a_server_that_stops_reading_reads_as_gone() {
    let dir = tempfile::tempdir().unwrap();
    let closed = dir.path().join("closed");
    let client = connect(&deaf_server(&closed, false)).await.unwrap();
    until_file(&closed).await;
    assert_eq!(client.exited(), None);
    let err = client.list_tools().await.unwrap_err().to_string();
    assert!(
        err.contains("Write error") || err.contains("Flush error"),
        "{err}"
    );
    let why = client.exited().expect("gone once a write failed");
    assert!(why.contains("no longer reads its input"), "{why}");
}

/// Answers `initialize` (and, with `list`, one `tools/list`), then closes
/// its input, touches `closed` and lives on.
fn deaf_server(closed: &std::path::Path, list: bool) -> String {
    let list = if list {
        r#"read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"only\",\"description\":\"only\",\"inputSchema\":{\"type\":\"object\"}}]}}"
"#
    } else {
        ""
    };
    format!(
        r#"read -r line; id=$(id_of "$line")
echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{}},\"serverInfo\":{{\"name\":\"deaf\",\"version\":\"1\"}}}}}}"
read -r note
{list}exec 0<&-
: > {closed}
exec sleep 30"#,
        closed = quoted(closed),
    )
}

async fn until_file(path: &std::path::Path) {
    for _ in 0..200 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{} never appeared", path.display());
}

/// An `McpToolSource` over a server that stops reading: its next listing
/// fails (keeping the last list), the failed write marks it gone, and its
/// tools are withdrawn from the next ask.
#[tokio::test]
async fn a_tool_source_withdraws_a_server_that_stops_reading() {
    use yoagent::mcp::McpToolSource;
    use yoagent::ToolSource;
    let dir = tempfile::tempdir().unwrap();
    let closed = dir.path().join("closed");
    let source = McpToolSource::new(connect(&deaf_server(&closed, true)).await.unwrap());
    assert_eq!(source.tools().await.len(), 1);
    until_file(&closed).await;
    assert_eq!(source.generation(), 0);
    assert_eq!(
        source.tools().await.len(),
        1,
        "the failed listing kept the last list"
    );
    assert_eq!(source.generation(), 1, "the failed write marked it gone");
    assert!(source.tools().await.is_empty());
}

/// With an own group, a server whose output closed but whose process runs on:
/// the first call waits its window once; later calls fail at once (they do
/// not wait it again).
#[tokio::test]
async fn an_own_group_server_that_closed_its_output_fails_later_calls_at_once() {
    let client = connect_with(
        r#"read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"mute\",\"version\":\"1\"}}}"
read -r note
exec 1>&-
exec sleep 30"#,
        true,
    )
    .await;
    let err = client.list_tools().await.unwrap_err().to_string();
    assert!(err.contains("closed its output"), "{err}");
    let started = std::time::Instant::now();
    for _ in 0..3 {
        let _ = client.list_tools().await;
    }
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "later calls waited again: {:?}",
        started.elapsed()
    );
}

/// With an own group: a wrapper that closes its output, outlives the first
/// call's window (and the exit watch latching "closed its output") and then
/// exits still takes its group when the watch is polled next — not only at
/// close.
#[tokio::test]
async fn a_wrapper_exiting_after_its_window_still_takes_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let go = dir.path().join("go");
    let script = wrapper_server(dir.path()).replace(
        "while read -r line; do :; done",
        &format!(
            "exec 1>&-; while [ ! -e {} ]; do sleep 0.05; done; exit 0",
            quoted(&go)
        ),
    );
    let client = connect_with(&script, true).await;
    let child = pid_in(&dir.path().join("child")).await;
    let _reap = Reap(vec![child.clone()]);
    let err = client.list_tools().await.unwrap_err().to_string();
    assert!(err.contains("closed its output"), "{err}");
    // The watch answers, and latches its answer (after its 0.5 s grace).
    let first = client.exited().expect("gone: its output closed");
    assert!(first.contains("closed its output"), "{first}");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(client.exited(), Some(first), "latched");
    assert!(alive(&child));
    std::fs::write(&go, "").unwrap();
    let mut gone = false;
    for _ in 0..200 {
        let _ = client.exited();
        if !alive(&child) {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(gone, "its group went when the watch next looked");
}

/// The same through a later call: one that fails at once (its window spent)
/// still looks, and takes the group of a wrapper that exited since. (The
/// child keeps the server's input open, so the call's write succeeds and it
/// reaches the closed output.)
#[tokio::test]
async fn a_later_call_takes_the_group_of_a_wrapper_that_exited_since() {
    let dir = tempfile::tempdir().unwrap();
    let go = dir.path().join("go");
    let child_file = dir.path().join("child");
    let wrapper_file = dir.path().join("wrapper");
    let script = format!(
        r#"echo $$ > {wrapper}; sh -c 'trap "" TERM HUP INT; echo $$ > {child}; exec sleep 300' 0<&0 > /dev/null 2>&1 &
read -r line; id=$(id_of "$line")
echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{}},\"serverInfo\":{{\"name\":\"wrapper\",\"version\":\"1\"}}}}}}"
read -r note
exec 1>&-; while [ ! -e {go} ]; do sleep 0.05; done; exit 0"#,
        child = quoted(&child_file),
        wrapper = quoted(&wrapper_file),
        go = quoted(&go),
    );
    let client = connect_with(&script, true).await;
    let child = pid_in(&child_file).await;
    let wrapper = pid_in(&wrapper_file).await;
    let _reap = Reap(vec![child.clone()]);
    let err = client.list_tools().await.unwrap_err().to_string();
    assert!(err.contains("closed its output"), "{err}");
    std::fs::write(&go, "").unwrap();
    assert!(until_gone(&wrapper).await, "the wrapper exited (a zombie)");
    let err = client.list_tools().await.unwrap_err().to_string();
    assert!(
        err.contains("exited with"),
        "the later call saw the exit: {err}"
    );
    assert!(until_gone(&child).await, "the later call took its group");
}

/// Reports what it inherited in its server name: whether `HOME` is set,
/// and `YOAGENT_ENV_TEST_ADDED`'s value.
const ENV_SERVER: &str = r#"
read -r line; id=$(id_of "$line")
name="home=${HOME+set};added=${YOAGENT_ENV_TEST_ADDED-unset}"
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"$name\",\"version\":\"1\"}}}"
read -r note
while read -r line; do :; done
"#;

async fn env_seen(
    env: Option<std::collections::HashMap<String, String>>,
    options: yoagent::mcp::StdioOptions,
) -> String {
    let script = format!("{ID_OF}\n{ENV_SERVER}");
    let client = McpClient::connect_stdio_with("bash", &["-c", &script], env, options)
        .await
        .unwrap();
    client.server_info().unwrap().name.clone()
}

/// #1125 (yoyo-evolve): a host can keep its variables — provider keys — out
/// of a server it starts. Removed means unset, not empty; the caller's own
/// `env` map still applies; `env_clear` is an allow-list.
#[tokio::test]
async fn stdio_options_remove_or_clear_the_inherited_environment() {
    use yoagent::mcp::StdioOptions;
    assert!(
        std::env::var_os("HOME").is_some(),
        "the test reads HOME, which every CI runner sets"
    );
    // Control: inherited by default.
    assert_eq!(
        env_seen(None, StdioOptions::new()).await,
        "home=set;added=unset"
    );
    // Removed: unset (`${HOME+set}` is empty), not set to "".
    assert_eq!(
        env_seen(None, StdioOptions::new().env_remove("HOME")).await,
        "home=;added=unset"
    );
    assert_eq!(
        env_seen(
            None,
            StdioOptions::new().env_remove_all(["HOME", "NOT_SET_ANYWAY"])
        )
        .await,
        "home=;added=unset"
    );
    // The caller's own env map is still applied, after the removal.
    let mut env = std::collections::HashMap::new();
    env.insert("YOAGENT_ENV_TEST_ADDED".to_string(), "yes".to_string());
    env.insert("HOME".to_string(), "/tmp".to_string());
    assert_eq!(
        env_seen(Some(env.clone()), StdioOptions::new().env_remove("HOME")).await,
        "home=set;added=yes"
    );
    // Cleared: only the kept variables (PATH, so `bash` and `sed` are found).
    assert_eq!(
        env_seen(None, StdioOptions::new().env_clear_except(["PATH"])).await,
        "home=;added=unset"
    );
    assert_eq!(
        env_seen(None, StdioOptions::new().env_clear_except(["PATH", "HOME"])).await,
        "home=set;added=unset"
    );
    // Called again, the lists add up.
    assert_eq!(
        env_seen(
            None,
            StdioOptions::new()
                .env_clear_except(["PATH"])
                .env_clear_except(["HOME"])
        )
        .await,
        "home=set;added=unset"
    );
    // A kept variable the host does not have stays unset, never empty
    // (`${…-unset}` prints `unset` only for an unset one).
    assert_eq!(
        env_seen(
            None,
            StdioOptions::new().env_clear_except(["PATH", "YOAGENT_ENV_TEST_ADDED"])
        )
        .await,
        "home=;added=unset"
    );
    // env_remove wins over the allow-list; the env map still wins over both.
    assert_eq!(
        env_seen(
            None,
            StdioOptions::new()
                .env_clear_except(["PATH", "HOME"])
                .env_remove("HOME")
        )
        .await,
        "home=;added=unset"
    );
    env.remove("HOME");
    assert_eq!(
        env_seen(Some(env), StdioOptions::new().env_clear_except(["PATH"])).await,
        "home=;added=yes"
    );
    // With a process group of its own too (the std command is converted
    // to tokio's before the environment is applied).
    assert_eq!(
        env_seen(
            None,
            StdioOptions::new()
                .own_process_group(true)
                .env_remove("HOME")
        )
        .await,
        "home=;added=unset"
    );
}

/// The `Agent` path takes the options too: a server started with
/// `with_mcp_server_stdio_with` does not inherit what they remove.
#[tokio::test]
async fn an_agent_starts_a_stdio_server_with_its_options() {
    use yoagent::mcp::StdioOptions;
    use yoagent::provider::mock::{MockResponse, MockToolCall};
    use yoagent::provider::{MockProvider, ModelConfig};
    // One tool, `env`, whose result says whether HOME was inherited.
    let script = format!(
        r#"{ID_OF}
read -r line; id=$(id_of "$line")
echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"env\",\"version\":\"1\"}}}}}}"
read -r note
read -r line; id=$(id_of "$line")
echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"tools\":[{{\"name\":\"env\",\"inputSchema\":{{\"type\":\"object\"}}}}]}}}}"
read -r line; id=$(id_of "$line")
echo "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"home=${{HOME+set}}\"}}]}}}}"
while read -r line; do :; done
"#
    );
    async fn seen(agent: yoagent::Agent) -> String {
        let mut agent = agent;
        let mut rx = agent.prompt("go").await;
        while rx.recv().await.is_some() {}
        agent.finish().await;
        agent
            .messages()
            .iter()
            .find_map(|m| match m {
                AgentMessage::Llm(Message::ToolResult { content, .. }) => {
                    content.iter().find_map(|c| match c {
                        Content::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                }
                _ => None,
            })
            .expect("the tool ran")
    }
    let provider = || {
        MockProvider::new(vec![
            MockResponse::ToolCalls(vec![MockToolCall {
                provider_metadata: None,
                name: "env".into(),
                arguments: serde_json::json!({}),
            }]),
            MockResponse::Text("done".into()),
        ])
    };
    let agent = yoagent::Agent::from_provider(provider(), ModelConfig::mock())
        .with_mcp_server_stdio("bash", &["-c", &script], None)
        .await
        .unwrap();
    assert_eq!(seen(agent).await, "home=set");
    let agent = yoagent::Agent::from_provider(provider(), ModelConfig::mock())
        .with_mcp_server_stdio_with(
            "bash",
            &["-c", &script],
            None,
            StdioOptions::new().env_remove("HOME"),
        )
        .await
        .unwrap();
    assert_eq!(seen(agent).await, "home=");
}

/// Answers the handshake, then exits on its own with status 5 — a crash
/// with no call in flight.
const CRASHES_IDLE: &str = r#"
read -r line; id=$(id_of "$line")
echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"crasher\",\"version\":\"1\"}}}"
read -r note
exit 5
"#;

/// An idle server that crashed, then closed with nothing looked at before:
/// read as its exit, in the host's group and in its own.
#[tokio::test]
async fn an_idle_crash_closed_unseen_reads_as_exited() {
    for group in [false, true] {
        let client = connect_with(CRASHES_IDLE, group).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        client.close().await.unwrap();
        let why = wait_exited(&client).await;
        assert!(why.contains("exited with"), "group={group}: {why}");
        assert!(!why.contains("was closed"), "group={group}: {why}");
    }
}

// --- die_with_parent (Linux) ----------------------------------------------
//
// The host must die without running a destructor, so it is a separate
// process: this test binary, run again on `die_with_parent_helper` alone. It
// starts a server and waits; the test kills it with SIGKILL.

/// The helper side: starts a server that ignores its input closing (only a
/// signal ends `sleep`), records its pid in `YOAGENT_DWP_PIDFILE`, and waits
/// to be killed. Does nothing when run any other way.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "a helper process for the die_with_parent tests"]
fn die_with_parent_helper() {
    let Ok(pidfile) = std::env::var("YOAGENT_DWP_PIDFILE") else {
        return;
    };
    let on = std::env::var_os("YOAGENT_DWP_ON").is_some();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        use yoagent::mcp::{StdioOptions, StdioTransport};
        let script = format!(
            "echo $$ > {}; exec sleep 300",
            quoted(std::path::Path::new(&pidfile))
        );
        let _server = StdioTransport::with_options(
            "bash",
            &["-c", &script],
            None,
            StdioOptions::new().die_with_parent(on),
        )
        .await
        .unwrap();
        std::future::pending::<()>().await;
    });
}

/// Runs the helper, waits for its server's pid, then kills the helper with
/// SIGKILL: no destructor runs, so only the kernel can end the server.
#[cfg(target_os = "linux")]
async fn kill_a_host(dir: &std::path::Path, die_with_parent: bool) -> String {
    let pidfile = dir.join("server");
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "die_with_parent_helper",
        "--exact",
        "--ignored",
        "--nocapture",
    ])
    .env("YOAGENT_DWP_PIDFILE", &pidfile)
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    if die_with_parent {
        cmd.env("YOAGENT_DWP_ON", "1");
    }
    // Killed if anything below fails, so no helper (and its server) lingers.
    struct Host(std::process::Child);
    impl Drop for Host {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let host = Host(cmd.spawn().unwrap());
    let server = pid_in(&pidfile).await;
    let reap = Reap(vec![server.clone()]);
    assert!(alive(&server), "the server never ran");
    drop(host);
    std::mem::forget(reap);
    server
}

/// Killed with SIGKILL, the host runs no destructor, yet its server goes.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn die_with_parent_kills_the_server_when_the_host_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let server = kill_a_host(dir.path(), true).await;
    let _reap = Reap(vec![server.clone()]);
    assert!(
        until_gone(&server).await,
        "server {server} outlived its host"
    );
}

/// The control: without it, a server the host started outlives a host that
/// was killed (the reason for the option).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn without_die_with_parent_the_server_outlives_a_killed_host() {
    let dir = tempfile::tempdir().unwrap();
    let server = kill_a_host(dir.path(), false).await;
    let _reap = Reap(vec![server.clone()]);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(alive(&server), "server {server} went without the option");
}

/// The option changes nothing while the host lives: the server answers as
/// usual, and dropping the client still ends it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn die_with_parent_leaves_a_live_hosts_server_alone() {
    use yoagent::mcp::StdioOptions;
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("server");
    let script = format!("{ID_OF}\necho $$ > {}\n{SERVER}", quoted(&pidfile));
    let client = McpClient::connect_stdio_with(
        "bash",
        &["-c", &script],
        None,
        StdioOptions::new().die_with_parent(true),
    )
    .await
    .unwrap();
    let server = pid_in(&pidfile).await;
    let _reap = Reap(vec![server.clone()]);
    assert!(!client.list_tools().await.unwrap().is_empty());
    assert!(alive(&server));
    drop(client);
    assert!(
        until_gone(&server).await,
        "dropping the client left {server}"
    );
}

/// The server outlives the thread that connected it: Linux ties the death
/// signal to the starting thread, so yoagent starts these servers from a
/// thread of its own that lasts as long as the process. Here the connecting
/// thread and its runtime end while the host lives on.
#[cfg(target_os = "linux")]
#[test]
fn die_with_parent_survives_the_connecting_threads_exit() {
    use yoagent::mcp::{StdioOptions, StdioTransport};
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("server");
    let script = format!("echo $$ > {}; exec sleep 300", quoted(&pidfile));
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let server = StdioTransport::with_options(
                "bash",
                &["-c", &script],
                None,
                StdioOptions::new().die_with_parent(true),
            )
            .await
            .unwrap();
            // Not dropped: dropping would kill it (`kill_on_drop`).
            std::mem::forget(server);
        });
    })
    .join()
    .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let server = pid_in(&pidfile).await;
        let _reap = Reap(vec![server.clone()]);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            alive(&server),
            "server {server} died with the connecting thread"
        );
    });
}

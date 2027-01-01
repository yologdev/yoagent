# yoagent-plugins

Run a [yoagent](https://github.com/yologdev/yoagent) `Extension` outside the
agent's process, in any language.

A plugin answers requests. At each hook it declared, the agent loop asks it
a question and waits for the answer: may this tool call run, is this input
acceptable, run this tool. So a plugin can do what a Rust `Extension` can,
and nothing more. The messages are a small protocol,
[`PROTOCOL.md`](PROTOCOL.md).

> The protocol is version 1; the crate's API may still change before 1.0.

## A plugin in Node

```js
import { definePlugin } from "yoagent-plugin";

definePlugin({
  name: "no-secrets",
  hooks: {
    beforeTool: ({ call }) =>
      JSON.stringify(call.arguments).includes(".env")
        ? { decision: "deny", reason: "that file holds secrets" }
        : { decision: "allow" },
  },
});
```

## Using it

```toml
[dependencies]
yoagent = "0.28.5"
yoagent-plugins = "0.1"
```

The default features are the two carriers a native host uses: `process` (a
child process) and `http` (a plugin at a URL). Both turn on yoagent's
`native` feature. A build for wasm32 takes neither
(`default-features = false`): there the URL carrier needs no feature.

```rust
use yoagent::provider::ModelConfig;
use yoagent::Agent;
use yoagent_plugins::Plugin;

// The host builds the whole command: program, arguments, environment,
// working directory, and any sandbox around it.
let mut command = tokio::process::Command::new("node");
command.arg("no-secrets.mjs");

let policy = Plugin::spawn(command).await?.required();
let agent = Agent::from_config(ModelConfig::mock()).with_extension(policy);
```

A plugin process is killed when its last handle is dropped. To let it finish
first, close it: its input ends, it gets the time given, and is killed only
if it has not gone by then.

```rust,ignore
policy.close(std::time::Duration::from_secs(5)).await;
```

`plugin.exited()` says why a plugin is gone: how its process exited and the
last lines it wrote to standard error. A command that starts other
processes (`npx`, a shell wrapper) can be given a process group of its own,
which is killed with it: `PluginOptions::new().own_process_group(true)`
(Unix).

## Replacing a plugin while the agent lives

An agent's extensions are fixed when it is built. Two types are that fixed
thing with a plugin inside, which the host may change:

```rust,ignore
// A policy that can be updated: each run uses the plugin that is in the
// slot when it starts. Required: no run starts while the slot is empty.
let policy = PluginSlot::new("policy").required();
let tools = Arc::new(PluginTools::new());
let agent = Agent::from_config(config)
    .with_extension(policy.clone())
    .with_tool_source(tools.clone());

policy.set(Plugin::spawn(command_v1).await?)?;
// ... later, a new version:
if let Some(old) = policy.set(Plugin::spawn(command_v2).await?)? {
    old.close(Duration::from_secs(5)).await;
}

// Tool plugins, loaded and removed at any time, also in the middle of a
// run. Their tools are offered as `<name>__<tool>` from the next turn.
let search = Plugin::spawn_with(search_command, PluginOptions::new().tools_only()).await?;
tools.set("search", search)?;
tools.remove("search");
```

The slot's mode and what it declares to the loop (`.required()`,
`.filters_tool_output()`) are the slot's own; a plugin that declares more
than its slot is refused. Nothing restarts by itself: the host starts the new plugin, puts it in, and
ends the old one. A run that started with the old plugin keeps it to its
end, so end the old one after its runs.

## Host functions

A plugin can ask the host for something while it answers: put a question to
the person, get an approval, say where the workspace is. The host grants
such functions by name, per plugin, and a plugin can call only what it was
granted:

```rust,ignore
struct AskOwner;

#[async_trait::async_trait]
impl HostFunction for AskOwner {
    async fn call(&self, call: HostCall<'_>) -> Result<serde_json::Value, HostError> {
        // `call.plugin` is the asking plugin's own name for itself. This
        // function was granted to one plugin, which is what says who asks.
        let answer = ask_the_person(call.arguments["question"].as_str()).await;
        Ok(serde_json::json!({ "answer": answer }))
    }
}

let options = PluginOptions::new().host_function("ask_owner", AskOwner);
let plugin = Plugin::spawn_with(command, options).await?;
```

```js
hooks: {
  beforeTool: async ({ call }, { host }) => {
    const { answer } = await host.call("ask_owner", { question: `Run ${call.name}?` });
    return answer === "yes" ? { decision: "allow" } : { decision: "deny", reason: "the owner said no" };
  },
}
```

A call belongs to the request the plugin is answering and ends with it: when
the host gives up on that request, the function is stopped (in a Worker,
through the object carrier, it runs to its end). A hook that
waits on a person should be given no time limit
(`with_timeout_for(Hook::BeforeTool, None)`). Which functions exist is the
host's own business; the protocol defines none.

One plugin is one extension. How several plugins combine, in which order
they run, and what a failure means are the loop's own rules for extensions.

## What a plugin can do

| Hook | Question |
|---|---|
| tools | Offer tools, to every run or to one run. |
| `input` | Is this input acceptable? |
| `before_model` | Add a note to this turn, or stop the run. |
| `before_tool` | Allow, rewrite or deny this tool call (the agent's own tools included). |
| `after_tool` | Keep or replace this tool output. |
| `stop` | Accept the answer, or send the model back to finish it. |
| `event` | Observe the run's events. |

A plugin that only offers tools is better written as an MCP server. This
protocol is for the hooks MCP has no place for.

## When a plugin cannot answer

A hook fails when the plugin answers an error, answers something unusable,
takes too long, or is gone. The plugin client then refuses on its behalf:

- A policy (`before_tool`) that cannot answer denies the call.
- An input check that cannot answer rejects the input.
- An output filter that cannot answer withholds the output.

Beyond that, a plugin installed with `.required()` fails the run, and an
advisory one (the default) is logged and the run goes on. The same holds
for a plugin's own `fail` answer: it ends the run only when the plugin is
required.

## What the host controls

- **The process.** `Plugin::spawn` takes a `tokio::process::Command`.
- **Trust.** `PluginOptions::new().tools_only()` uses a plugin's tools and
  none of its hooks. The plugin is told.
- **Time.** `with_hook_timeout`, `with_timeout_for(hook, limit)` (`None`
  for a hook a person answers) and `with_tool_timeout`.
- **What it is.** `plugin.info()` gives the name, version, hooks and tools
  (each with the `source` inside the plugin that offers it) without
  starting a run.
- **Measuring.** `plugin.timings()` / `take_timings()` give, per kind of
  request and per tool, how many were made, how many failed or were cut
  off, and their total and longest time as the host saw them.
- **Logs.** A plugin's log lines are `tracing` events with target
  `yoagent_plugins::plugin` and the fields `plugin`, `run_id` and `source`.

## Carriers

The protocol does not depend on how messages travel. Three ways are
specified in [`PROTOCOL.md`](PROTOCOL.md):

- **A child process** (`Plugin::spawn`, feature `process`): JSON lines over
  standard input and output.
- **A URL** (`Plugin::connect_http`, feature `http`): every message is a
  `POST`; the reply is the response, or the last line of a streamed one
  when the plugin calls the host while it answers. On wasm32 (a Worker) it
  needs no feature: the runtime's `fetch` carries the requests.
- **A JavaScript object** in a Cloudflare Worker, through
  [`yoagent-workers`](../yoagent-workers).

Anything else that implements `Carrier` works with `Plugin::connect`.
Without the default features the crate builds for wasm32, where the URL
carrier is the one it has of its own.

### A plugin at a URL

```rust,ignore
use yoagent_plugins::{HttpOptions, Plugin, PluginOptions};

let http = HttpOptions::new().header("Authorization", "Bearer …")?;
let plugin = Plugin::connect_http_with("https://plugins.example/policy", http, PluginOptions::new()).await?;
```

Requests go out with the HTTP client yoagent builds for itself
(`yoagent::http::client`): it trusts the certificates the host added with
`yoagent::tls::add_root_certificates`, and follows a redirect only within
the URL's origin, so the headers do not travel to another host. Errors and
logs name the URL's origin only, and a header value or a piece of the URL
that a server quotes back is replaced with `[redacted]`. A request that
fails (an error status, a body that is not the reply) fails that hook, by
the rules below; the plugin is not considered gone, except when a server
that named a session no longer knows it. `plugin.close(grace)` tells such
a server the session is over.

In a Worker the same call uses the runtime's `fetch`, which has its own
certificates and follows redirects by its own rules: there a redirect to
another host takes the headers along, so give a URL that does not redirect.

The server side is in both SDKs: `httpPlugin(definition)` is a web
`fetch` handler (a Worker, Deno, Bun), `serveHttp` in
[`sdk/node/serve-http.mjs`](sdk/node/serve-http.mjs) puts Node's server in
front of it, and Python has `plugin.serve_http(port=…)`. None of them
checks credentials: that is for whatever stands in front.

On Cloudflare, serve `httpPlugin` from a Durable Object (its `fetch`
method), not from a plain Worker's `fetch`. It keeps each session in
memory, and over HTTP the answer to a host call and a `cancel` arrive as
requests of their own. In a plain Worker that fails for two reasons, both
seen on a deployed Worker (2026-12-27):

- The runtime ends a response that waits for something only another
  request can bring, within a fraction of a second. So a hook that calls
  the host ends without its reply, and the host treats the hook as failed.
- Requests are spread over many instances, so a later message usually
  reaches one that does not hold the session (answered `404`).

A Durable Object is one object for every request, and may wait for another
request.

## SDKs

- JavaScript: [`sdk/node`](sdk/node) (package `yoagent-plugin`, with types).
  `definePlugin` runs a process as a plugin, `httpPlugin` / `serveHttp`
  serve it at a URL, and `createPlugin` makes it an object for a Cloudflare
  Worker through [`yoagent-workers`](../yoagent-workers).
- Python: [`sdk/python`](sdk/python) (package `yoagent-plugin`).
  `plugin.run()` for a process, `plugin.serve_http()` for a URL.

Neither has dependencies. Both are published as `yoagent-plugin`:
`npm install yoagent-plugin` and `pip install yoagent-plugin`.

Another language needs no SDK. It implements [`PROTOCOL.md`](PROTOCOL.md)
directly and checks itself with the [conformance suite](conformance/README.md),
as the Go plugin in [`conformance/plugins/go`](conformance/plugins/go) does
with the standard library alone:

```bash
cargo run --example conformance -- node conformance/plugins/conformance.mjs
# A plugin served at a URL: the program prints the port it listens on.
cargo run --example conformance -- --http node conformance/plugins/conformance.mjs --http
```

## Not yet

- Progress from a running tool, and restarting a plugin that exited.
- `die_with_parent` and Windows process groups for a plugin process.

# yoagent-plugins

Run a [yoagent](https://github.com/yologdev/yoagent) `Extension` outside the
agent's process, in any language.

A plugin answers requests. At each hook it declared, the agent loop asks it
a question and waits for the answer: may this tool call run, is this input
acceptable, run this tool. So a plugin can do what a Rust `Extension` can,
and nothing more. The messages are a small protocol,
[`PROTOCOL.md`](PROTOCOL.md).

> Not released yet. The protocol is version 1; the crate's API may still
> change before its first release.

## A plugin in Node

```js
import { definePlugin } from "./yoagent-plugin.mjs";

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
- **Logs.** A plugin's log lines are `tracing` events with target
  `yoagent_plugins::plugin` and the fields `plugin`, `run_id` and `source`.

## Carriers

The protocol does not depend on how messages travel. `Plugin::spawn` uses a
child process (JSON lines over standard input and output). Anything else
that implements `Carrier` works with `Plugin::connect`; without the default
`process` feature the crate has no carrier of its own and builds for
wasm32.

## SDKs

- JavaScript: [`sdk/node/yoagent-plugin.mjs`](sdk/node/yoagent-plugin.mjs). `definePlugin` runs a
  Node process as a plugin; `createPlugin` makes the same plugin as an object
  (`send(message)`), for a Cloudflare Worker through
  [`yoagent-workers`](../yoagent-workers).
- Python: [`sdk/python/yoagent_plugin.py`](sdk/python/yoagent_plugin.py)

Both are single files with no dependencies. Another language implements
[`PROTOCOL.md`](PROTOCOL.md) directly and checks itself with the
[conformance suite](conformance/README.md):

```bash
cargo run --example conformance -- node conformance/plugins/conformance.mjs
```

## Not yet

- Calls from a plugin to the host (a draft in the protocol, not part of
  version 1).
- Carriers for JavaScript objects and HTTP.
- Progress from a running tool, and restarting a plugin that exited.
- A graceful close. Dropping the last `Plugin` closes the process's input
  and kills it at once; process groups and exit reasons are not handled
  yet.

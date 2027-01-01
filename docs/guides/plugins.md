# Plugins in Other Languages

An [extension](../concepts/extensions.md) is Rust code inside the agent. A
**plugin** is the same thing outside it: a program in any language that the
agent loop asks a question at each hook and waits for the answer. May this
tool call run? Is this input acceptable? Run this tool.

Plugins come from a separate crate, [`yoagent-plugins`], which turns one
plugin into one `Extension`. yoagent's core does not depend on it.

> `yoagent-plugins` is on crates.io from 0.1.0, which needs yoagent 0.28.5
> or later. The protocol is version 1; the crate's API may still change
> before 1.0.

## When to use one

- **A plugin**: the logic must not be Rust (a team's policy in Python, an
  existing JavaScript package), or must run somewhere else (another
  process, another machine, a sandbox), and it needs a hook: judging tool
  calls, checking input, filtering output, adding notes, verifying an
  answer.
- **An MCP server** ([guide](mcp.md)): the program only offers tools.
- **An `Extension`** in Rust: everything else. It is faster, and a plugin
  can never do more than an extension can.

## A plugin

In JavaScript (Node, Bun):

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

In Python:

```python
from yoagent_plugin import Plugin

plugin = Plugin("no-secrets")

@plugin.hook("before_tool")
def judge(params, ctx):
    if ".env" in str(params["call"]["arguments"]):
        return {"decision": "deny", "reason": "that file holds secrets"}
    return {"decision": "allow"}

plugin.run()
```

Both SDKs are published as `yoagent-plugin`: `npm install yoagent-plugin`
and `pip install yoagent-plugin`. Their source is in the repository under
[`integrations/yoagent-plugins/sdk`][sdk]. A plugin declares the hooks it wants and
is asked only those:

| Hook | Asked | It answers |
|---|---|---|
| `input` | A run's input, before the model sees it | pass, or reject with a reason |
| `before_model` | Before each model request | continue, add a note, stop or fail the run |
| `before_tool` | Before any tool call runs | allow, deny with a reason, or rewrite the arguments |
| `after_tool` | After a tool ran | the output, changed or not |
| `stop` | The model ended its answer | accept, continue with a message, or fail the run |
| `event` | The run's events | nothing: it observes |

A plugin may also offer tools, for every run or for one run alone.

## Using it

```toml
[dependencies]
yoagent = "0.28.5"
yoagent-plugins = "0.1"
```

The default features are the two carriers a native host uses: `process` (a
child process) and `http` (a plugin at a URL). Both turn on yoagent's
`native` feature. A Worker build takes neither
(`default-features = false`): there the URL carrier needs no feature.

```rust,ignore
use yoagent::provider::ModelConfig;
use yoagent::Agent;
use yoagent_plugins::Plugin;

// The host builds the whole command: program, arguments, environment,
// working directory, and any sandbox around it.
let mut command = tokio::process::Command::new("node");
command.arg("no-secrets.mjs");

let policy = Plugin::spawn(command).await?.required();
let agent = Agent::from_config(ModelConfig::anthropic("claude-sonnet-5", "Claude Sonnet 5"))
    .with_extension(policy);
```

The same plugin can be reached three ways:

| Where the plugin runs | How | Plugin side |
|---|---|---|
| A child process | `Plugin::spawn(command)` | `definePlugin(...)`, `plugin.run()` |
| At a URL | `Plugin::connect_http(url)` | `httpPlugin(...)` / `serveHttp(...)`, `plugin.serve_http()` |
| In a Cloudflare Worker (the same Worker, another one, a Durable Object, or one loaded at run time) | `yoagent_workers::plugin::connect(object)` | `createPlugin(...)` |

For a URL, `HttpOptions::header` sets the credentials to send. Requests use
yoagent's own HTTP rules: the root certificates added with
`yoagent::tls::add_root_certificates` are trusted, redirects are followed
only within the URL's origin, and a credential a server quotes back is
replaced with `[redacted]` in errors and logs. An agent in a Worker reaches
a URL the same way, through the runtime's `fetch`, whose certificates and
redirect rules then apply.

## When a plugin cannot answer

A plugin is a program that can crash, hang, or answer nonsense. What the
agent does then never depends on luck:

- A **policy** (`before_tool`) that cannot answer **denies** the call.
- An **input check** that cannot answer **rejects** the input.
- An **output filter** (`after_tool` of a plugin that declares
  `filters_tool_output`) that cannot answer **withholds** the output.

Beyond that, a plugin installed with `.required()` fails the run, and an
advisory one (the default) is logged and the run goes on. Each hook has a
time limit (`with_hook_timeout`, `with_timeout_for`, `with_tool_timeout`);
a hook that a person answers can be given none.

## What the host can give and take

- **Host functions.** A plugin can call back into the host while it answers
  (`ctx.host.call("ask_user", {...})`), but only functions the host granted
  that plugin by name: `PluginOptions::new().host_function("ask_user", f)`.
- **Tools only.** `PluginOptions::new().tools_only()` uses a plugin's tools
  and none of its hooks.
- **Replacing a plugin.** `PluginSlot` is an extension whose plugin can be
  swapped between runs; `PluginTools` is a tool source whose plugins can be
  loaded and removed in the middle of a run.
- **Measuring.** `plugin.timings()` says how long each kind of request and
  each tool took, as the host saw it.
- **Ending.** `plugin.close(grace)` lets a process finish; `plugin.exited()`
  says why one is gone, with the last lines it wrote to standard error.

## Another language

There is no SDK to wait for. The protocol is a short document,
[`PROTOCOL.md`][protocol]: JSON messages, one per line, over standard input
and output. A plugin that implements it checks itself with the
[conformance suite][conformance]:

```bash
cargo run --manifest-path integrations/yoagent-plugins/Cargo.toml --example conformance -- ./my-plugin
# For a plugin served at a URL: the program prints the port it listens on.
cargo run --manifest-path integrations/yoagent-plugins/Cargo.toml --example conformance -- --http ./my-plugin-server
```

The repository holds such a plugin [written in Go][go] with the standard
library alone; it passes every case.

[`yoagent-plugins`]: https://github.com/yologdev/yoagent/tree/main/integrations/yoagent-plugins
[sdk]: https://github.com/yologdev/yoagent/tree/main/integrations/yoagent-plugins/sdk
[protocol]: https://github.com/yologdev/yoagent/blob/main/integrations/yoagent-plugins/PROTOCOL.md
[conformance]: https://github.com/yologdev/yoagent/tree/main/integrations/yoagent-plugins/conformance
[go]: https://github.com/yologdev/yoagent/tree/main/integrations/yoagent-plugins/conformance/plugins/go

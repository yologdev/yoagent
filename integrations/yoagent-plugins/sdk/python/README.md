# yoagent-plugin (Python)

Write a [yoagent](https://github.com/yologdev/yoagent) plugin in Python:
hooks and tools that the agent loop asks while it runs. One file, standard
library only, Python 3.9 or later.

> Not on PyPI yet. Until it is, copy `yoagent_plugin.py`, or
> `pip install` this folder.

```python
from yoagent_plugin import Plugin

plugin = Plugin("no-secrets")

@plugin.hook("before_tool")
def judge(params, ctx):
    if ".env" in str(params["call"]["arguments"]):
        return {"decision": "deny", "reason": "that file holds secrets"}
    return {"decision": "allow"}

@plugin.tool("shout", "Upper-case a text", {"type": "object", "properties": {"text": {"type": "string"}}})
def shout(arguments, ctx):
    return arguments["text"].upper()

plugin.run()
```

## Two ways to run it

| Call | The plugin is | Host side (Rust) |
|---|---|---|
| `plugin.run()` | this process, over standard input and output | `Plugin::spawn(command)` |
| `plugin.serve_http(port=8787)` | an HTTP server | `Plugin::connect_http(url)` |

With `run()`, standard output belongs to the protocol: log with
`plugin.log(...)` or to standard error, never with `print`.

`serve_http` checks no credentials and listens on the loopback address
unless told otherwise. One plugin object answers every host that connects.

## What a hook or tool gets

- Hooks: `input`, `before_model`, `before_tool`, `after_tool`, `stop`
  (each `function(params, ctx)`), and `event` (`function(params)`, answers
  nothing). Parameters and answers are the protocol's own JSON.
- Tools return a string, or `{"content": [...], "details": ..., "is_error": ...}`.
- Each request runs on its own thread: guard state that hooks share.
- `ctx.cancelled` is a `threading.Event`, set when the host gives up.
- `ctx.host.call(name, arguments)` calls a function the host granted this
  plugin (`ctx.host.functions` lists them); it raises `HostCallError`.
- `Plugin(name, filters_tool_output=True)` when `after_tool` redacts.
- `@plugin.on_initialize`, `@plugin.on_run_start` (may return
  `{"tools": [...]}` for that run alone), `@plugin.on_run_end`.

The full rules are in
[`PROTOCOL.md`](https://github.com/yologdev/yoagent/blob/main/integrations/yoagent-plugins/PROTOCOL.md).

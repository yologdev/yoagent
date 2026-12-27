# yoagent-plugin (JavaScript)

Write a [yoagent](https://github.com/yologdev/yoagent) plugin in JavaScript:
hooks and tools that the agent loop asks while it runs. No dependencies.

> Not on npm yet. Until it is, copy `yoagent-plugin.mjs` (and
> `serve-http.mjs` for Node's HTTP server), or install from this folder.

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
  tools: [
    {
      name: "shout",
      description: "Upper-case a text",
      parameters: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
      execute: ({ text }) => text.toUpperCase(),
    },
  ],
});
```

## Three ways to run the same definition

| Function | The plugin is | Host side (Rust) |
|---|---|---|
| `definePlugin(definition)` | this process, over standard input and output | `Plugin::spawn(command)` |
| `httpPlugin(definition)` | a web `fetch` handler (a Worker, Deno, Bun); `serveHttp(definition, { port })` from `yoagent-plugin/serve-http` puts Node's server in front | `Plugin::connect_http(url)` |
| `createPlugin(definition)` | an object with `send(message)`, for a Cloudflare Worker | `yoagent_workers::plugin::connect(object)` |

In a child process standard output belongs to the protocol: log with
`log(message, level)` or to standard error, never with `console.log`.

`httpPlugin` and `serveHttp` check no credentials. `serveHttp` listens on
the loopback address unless told otherwise; put something that checks who
calls in front before it is reachable from elsewhere.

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

## The definition

- `hooks`: any of `input`, `beforeModel`, `beforeTool`, `afterTool`, `stop`
  (each `(params, { signal, host }) => answer`) and `event` (observes,
  answers nothing). Parameters and answers are the protocol's own JSON, in
  snake_case; `yoagent-plugin.d.mts` types the common members.
- `tools`: `{ name, description, parameters, execute(args, ctx) }`.
  `execute` returns a string or `{ content, details?, is_error? }`.
- `signal` aborts when the host gives up on the request.
- `host.call(name, args)` calls a function the host granted this plugin;
  `host.functions` lists them.
- `filtersToolOutput: true` when `afterTool` redacts: the host then
  withholds output this plugin could not check.
- `onInitialize`, `onRunStart` (may return `{ tools }` for that run alone),
  `onRunEnd`, `events` (the event types to receive).

The full rules are in
[`PROTOCOL.md`](https://github.com/yologdev/yoagent/blob/main/integrations/yoagent-plugins/PROTOCOL.md).

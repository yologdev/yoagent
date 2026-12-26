// yoagent plugin SDK for JavaScript: the protocol in PROTOCOL.md.
//
// As a child process (Node, Bun):
//
//   import { definePlugin } from "./yoagent-plugin.mjs";
//   definePlugin({
//     name: "policy",
//     hooks: { beforeTool: ({ call }) => ({ decision: "allow" }) },
//     tools: [{ name, description, parameters, execute: (args, ctx) => "text" }],
//   });
//
// As an object (a Cloudflare Worker, or anything that calls `send`):
//
//   import { createPlugin } from "./yoagent-plugin.mjs";
//   const plugin = createPlugin({ name: "policy", hooks: { ... } });
//   // plugin.send(message) resolves to the reply
//
// Hook parameters and answers are the protocol's own JSON (snake_case).
// In a child process standard output is the protocol's: log with `log(...)`
// or to standard error, never with console.log. This file uses nothing of
// Node outside `definePlugin`.

export const PROTOCOL = 1;

const HOOKS = {
  input: "input",
  beforeModel: "before_model",
  beforeTool: "before_tool",
  afterTool: "after_tool",
  stop: "stop",
  event: "event",
};

/** An error with a protocol code; anything else thrown is answered -32000. */
class ProtocolError extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}

// Where a message of the plugin's own goes: set by `definePlugin` (the
// host, over standard output). An object plugin has no way to the host.
let toHost = null;

/**
 * Log. In a child process the line goes through the host; `level` is
 * "error", "warn", "info" or "debug", and `runId` and `source` say what the
 * line is about, when known. As an object, it goes to the console.
 */
export function log(message, level = "info", { runId, source } = {}) {
  if (toHost) {
    toHost({ method: "log", params: { level, message: String(message), run_id: runId, source } });
  } else if (globalThis.process?.stderr?.write && globalThis.navigator?.userAgent !== "Cloudflare-Workers") {
    // A process (Node, Bun): never standard output, which may be the
    // protocol's, as when a plugin logs before it calls `definePlugin`.
    globalThis.process.stderr.write(`${message}\n`);
  } else {
    (console[level] ?? console.log).call(console, String(message));
  }
}

function toolResult(value) {
  if (typeof value === "string") return { content: [{ type: "text", text: value }] };
  if (value === undefined || value === null) return { content: [] };
  if (typeof value !== "object" || Array.isArray(value)) {
    throw new Error("a tool returns a string or { content, details?, is_error? }");
  }
  return { content: [], ...value };
}

function describe({ name, description = "", parameters, source }) {
  return { name, description, parameters: parameters ?? { type: "object", properties: {} }, source };
}

/**
 * A plugin as an object: `send(message)` takes one protocol message and
 * resolves to its reply (nothing, for a notification). The definition is
 * the same in both forms:
 *
 * - `tools`: `{ name, description, parameters, source?, execute(args, ctx) }`.
 *   `execute` returns a string, or `{ content, details?, is_error? }`.
 *   `ctx` is `{ runId, callId, signal }`; `signal` aborts when the host
 *   gives up on the call.
 * - `hooks`: any of `input`, `beforeModel`, `beforeTool`, `afterTool`,
 *   `stop`, each `(params, { signal }) => answer`, and `event`, which gets
 *   `(params)` and answers nothing.
 * - `onInitialize(params)`: sees what the host said when it started the
 *   plugin (`host`, `tools_only`). Throw to refuse to start.
 * - `onRunStart(params)` may return `{ tools }` for that run alone;
 *   `onRunEnd(params)`.
 * - `events`: the event types to receive (all, when left out).
 */
export function createPlugin({
  name,
  version,
  tools = [],
  hooks = {},
  filtersToolOutput = false,
  rechecksModifiedCalls = false,
  messages = false,
  events,
  onInitialize,
  onRunStart,
  onRunEnd,
}) {
  // A misspelt hook would be a policy that is never asked.
  for (const [key, hook] of Object.entries(hooks)) {
    if (!(key in HOOKS)) {
      throw new Error(`unknown hook \`${key}\`: the hooks are ${Object.keys(HOOKS).join(", ")}`);
    }
    if (hook != null && typeof hook !== "function") throw new Error(`hook \`${key}\` is not a function`);
  }
  const byMethod = new Map();
  for (const [key, method] of Object.entries(HOOKS)) {
    if (hooks[key]) byMethod.set(method, hooks[key]);
  }
  const declared = [...byMethod.keys()];
  if (onRunStart || onRunEnd) declared.unshift("run");
  const toolsByName = new Map(tools.map((tool) => [tool.name, tool]));
  const runTools = new Map(); // run id -> Map(name -> tool), for runs with their own
  const running = new Map(); // request id -> AbortController

  async function handle(method, params, signal) {
    switch (method) {
      case "initialize":
        if (!Number.isInteger(params.protocol) || params.protocol < PROTOCOL) {
          throw new Error(`the host speaks protocol ${params.protocol}, this plugin ${PROTOCOL}`);
        }
        await onInitialize?.(params);
        return {
          protocol: PROTOCOL,
          name,
          version,
          hooks: declared,
          tools: tools.map(describe),
          filters_tool_output: filtersToolOutput,
          rechecks_modified_calls: rechecksModifiedCalls,
          messages,
          events,
        };
      case "run/start": {
        const started = (await onRunStart?.(params)) ?? {};
        if (!started.tools) return {};
        runTools.set(params.run_id, new Map(started.tools.map((tool) => [tool.name, tool])));
        return { tools: started.tools.map(describe) };
      }
      case "run/end":
        runTools.delete(params.run_id);
        await onRunEnd?.(params);
        return {};
      case "tool/call": {
        const { call } = params;
        if (call === null || typeof call !== "object") throw new ProtocolError(-32602, "no `call`");
        const tool = (runTools.get(params.run_id) ?? toolsByName).get(call.name);
        if (!tool) throw new ProtocolError(-32602, `no tool named ${call.name}`);
        const ctx = { runId: params.run_id, callId: call.id, signal };
        return toolResult(await tool.execute(call.arguments, ctx));
      }
      default: {
        const hook = method === "event" ? undefined : byMethod.get(method);
        if (!hook) throw new ProtocolError(-32601, `unknown method ${method}`);
        return (await hook(params, { signal })) ?? {};
      }
    }
  }

  /** One message in; its reply out, or nothing. Never throws. */
  async function send(message) {
    if (message === null || typeof message !== "object" || Array.isArray(message)) return;
    const { id, method } = message;
    const isRequest = typeof id === "number" || typeof id === "string";
    if (typeof method !== "string") {
      // With a `result` or an `error` it is a reply (to a request of this
      // plugin's own), not a broken request.
      if (isRequest && !("result" in message) && !("error" in message)) {
        return { id, error: { code: -32600, message: "a request has a method" } };
      }
      return;
    }
    const given = message.params;
    const params = given !== null && typeof given === "object" && !Array.isArray(given) ? given : {};
    if (!isRequest) {
      // A notification: nothing is answered, and nothing it throws gets out.
      try {
        // Abort may be refused where the request belongs to another call of
      // this Worker; the host has stopped waiting either way.
      if (method === "cancel") running.get(params.id)?.abort();
        else if (method === "event") await byMethod.get("event")?.(params);
      } catch (error) {
        log(`${method}: ${error?.message ?? error}`, "warn");
      }
      return;
    }
    const abort = new AbortController();
    running.set(id, abort);
    try {
      const result = await handle(method, params, abort.signal);
      return { id, result };
    } catch (error) {
      const code = error instanceof ProtocolError ? error.code : -32000;
      return { id, error: { code, message: String(error?.message ?? error) } };
    } finally {
      running.delete(id);
    }
  }

  return { send };
}

/**
 * Run this process as a plugin: `createPlugin` behind standard input and
 * output, one JSON message per line.
 */
export function definePlugin(definition) {
  const plugin = createPlugin(definition);
  const write = (message) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  toHost = write;
  async function receive(line) {
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      return;
    }
    const reply = await plugin.send(message);
    if (reply) write(reply);
  }

  // Lines end at "\n" and nowhere else: U+2028 and U+2029 are legal inside
  // a JSON string, and a line reader that splits there would cut a message
  // in two. Bytes that are not UTF-8 decode to U+FFFD.
  const decoder = new TextDecoder("utf-8");
  let pending = "";
  process.stdin.on("data", (chunk) => {
    pending += decoder.decode(chunk, { stream: true });
    let end;
    while ((end = pending.indexOf("\n")) !== -1) {
      const line = pending.slice(0, end);
      pending = pending.slice(end + 1);
      if (line.trim() !== "") receive(line);
    }
  });
  // The host closed our input: it is gone, or done with us.
  process.stdin.on("end", () => process.exit(0));
}

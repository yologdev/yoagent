// yoagent plugin SDK for Node and Bun: the protocol in PROTOCOL.md, over the
// child-process carrier.
//
//   import { definePlugin } from "./yoagent-plugin.mjs";
//   definePlugin({
//     name: "policy",
//     hooks: { beforeTool: ({ call }) => ({ decision: "allow" }) },
//     tools: [{ name, description, parameters, execute: (args, ctx) => "text" }],
//   });
//
// Hook parameters and answers are the protocol's own JSON (snake_case).
// Standard output is the protocol's: log with `log(...)` or to standard
// error, never with console.log.

import readline from "node:readline";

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

function send(message) {
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
}

/**
 * Log through the host. `level` is "error", "warn", "info" or "debug";
 * `runId` and `source` say what the line is about, when known.
 */
export function log(message, level = "info", { runId, source } = {}) {
  send({ method: "log", params: { level, message: String(message), run_id: runId, source } });
}

function toolResult(value) {
  if (typeof value === "string") return { content: [{ type: "text", text: value }] };
  return value ?? { content: [] };
}

function describe({ name, description = "", parameters, source }) {
  return { name, description, parameters: parameters ?? { type: "object", properties: {} }, source };
}

/**
 * Run this process as a plugin.
 *
 * - `tools`: `{ name, description, parameters, source?, execute(args, ctx) }`.
 *   `execute` returns a string, or `{ content, details?, is_error? }`.
 *   `ctx` is `{ runId, callId, signal }`; `signal` aborts when the host
 *   gives up on the call.
 * - `hooks`: any of `input`, `beforeModel`, `beforeTool`, `afterTool`,
 *   `stop`, `event`, each `(params, { signal }) => answer`.
 * - `onRunStart(params)` may return `{ tools }` for that run alone;
 *   `onRunEnd(params)`.
 * - `events`: the event types to receive (all, when left out).
 */
export function definePlugin({
  name,
  version,
  tools = [],
  hooks = {},
  filtersToolOutput = false,
  rechecksModifiedCalls = false,
  messages = false,
  events,
  onRunStart,
  onRunEnd,
}) {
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
        if (!(params.protocol >= PROTOCOL)) {
          throw new Error(`the host speaks protocol ${params.protocol}, this plugin ${PROTOCOL}`);
        }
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

  const lines = readline.createInterface({ input: process.stdin });
  lines.on("line", async (line) => {
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      return;
    }
    if (message === null || typeof message !== "object" || Array.isArray(message)) return;
    const { id, method } = message;
    const params = message.params ?? {};
    if (typeof method !== "string") return;
    if (id === undefined || id === null) {
      // A notification: nothing is answered, and nothing it throws gets out.
      try {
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
      send({ id, result });
    } catch (error) {
      const code = error instanceof ProtocolError ? error.code : -32000;
      send({ id, error: { code, message: String(error?.message ?? error) } });
    } finally {
      running.delete(id);
    }
  });
  // The host closed our input: it is gone, or done with us.
  lines.on("close", () => process.exit(0));
}

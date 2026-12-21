// yoagent plugin SDK for Node (and Bun): the protocol in PROTOCOL.md.
//
//   import { definePlugin } from "./yoagent-plugin.mjs";
//   definePlugin({
//     name: "policy",
//     hooks: { beforeTool: ({ call }) => ({ decision: "allow" }) },
//     tools: [{ name, description, parameters, execute: (args, ctx) => "text" }],
//   });
//
// stdout is the protocol's: log with `log(...)` or to stderr, never console.log.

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

function send(message) {
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
}

/** Log through the host (its `tracing`, target `yoagent_plugins::plugin`). */
export function log(message, level = "info") {
  send({ method: "log", params: { level, message: String(message) } });
}

function toolResult(value) {
  if (typeof value === "string") return { content: [{ type: "text", text: value }] };
  return value ?? { content: [] };
}

export function definePlugin({
  name,
  tools = [],
  hooks = {},
  filtersToolOutput = false,
  rechecksModifiedCalls = false,
  messages = false,
  onRunStart,
  onRunEnd,
}) {
  const byMethod = new Map();
  for (const [key, method] of Object.entries(HOOKS)) {
    if (hooks[key]) byMethod.set(method, hooks[key]);
  }
  const toolsByName = new Map(tools.map((tool) => [tool.name, tool]));
  const running = new Map(); // request id -> AbortController

  async function handle(method, params, signal) {
    switch (method) {
      case "initialize":
        if (params.protocol !== PROTOCOL) {
          throw new Error(`the host speaks protocol ${params.protocol}, this plugin ${PROTOCOL}`);
        }
        return {
          protocol: PROTOCOL,
          name,
          hooks: [...byMethod.keys()],
          tools: tools.map(({ name, description, parameters }) => ({ name, description, parameters })),
          filters_tool_output: filtersToolOutput,
          rechecks_modified_calls: rechecksModifiedCalls,
          messages,
        };
      case "run/start":
        await onRunStart?.(params);
        return {};
      case "run/end":
        await onRunEnd?.(params);
        return {};
      case "tool/call": {
        const tool = toolsByName.get(params.call.name);
        if (!tool) throw new Error(`no tool named ${params.call.name}`);
        const ctx = { runId: params.run_id, callId: params.call.id, signal };
        return toolResult(await tool.execute(params.call.arguments, ctx));
      }
      default: {
        const hook = byMethod.get(method);
        if (!hook) throw new Error(`unknown method ${method}`);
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
    const { id, method, params = {} } = message;
    if (id === undefined) {
      // A notification: nothing is answered.
      if (method === "cancel") running.get(params.id)?.abort();
      else if (method === "event") await byMethod.get("event")?.(params);
      return;
    }
    const abort = new AbortController();
    running.set(id, abort);
    try {
      const result = await handle(method, params, abort.signal);
      send({ id, result });
    } catch (error) {
      send({ id, error: { code: -32000, message: String(error?.message ?? error) } });
    } finally {
      running.delete(id);
    }
  });
  // The host closed our input: it is gone.
  lines.on("close", () => process.exit(0));
}

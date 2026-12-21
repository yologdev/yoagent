// Runs a plugin written for yoagent-rutis (a `definePlugin` module that
// registers one handler on the `yoagent` service) over the yoagent-plugins
// protocol, without rutis: the spike's test of whether the pi adapter needs
// rutis's Node runtime or only the `yoagent` contract (`yoagent.d.ts`).
//
//   node rutis-style-host.mjs <plugin file> '<config json>'

import { registerHooks } from "node:module";
import { pathToFileURL } from "node:url";
import readline from "node:readline";

const compat = new URL("./rutis-compat.mjs", import.meta.url).href;
registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "@arcships/rutis") return { url: compat, shortCircuit: true };
    return next(specifier, context);
  },
});

const [file, configJson = "{}"] = process.argv.slice(2);
const send = (message) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
// stdout is the protocol's: whatever the plugin or its packages print goes to stderr.
console.log = console.info = console.debug = (...args) => console.error(...args);

let registered; // { name, handler, options }
const cleanups = [];
const yoagent = {
  register(name, handler, options = {}) {
    if (registered) throw new Error("this host runs one handler per process");
    registered = { name, handler, options };
    return () => {};
  },
  log: async (level, message) => send({ method: "log", params: { level, message: String(message) } }),
};
const ctx = {
  use: (name) => {
    if (name === "yoagent") return yoagent;
    throw new Error(`service ${name} is not provided`);
  },
  // Optional host services (dialogs, approvals): none in this spike.
  get: (name) => (name === "yoagent" ? yoagent : undefined),
  effect: (cleanup) => {
    cleanups.push(cleanup);
    return () => {};
  },
};

const spec = (await import(pathToFileURL(file).href)).default;
await spec.apply(ctx, JSON.parse(configJson));
if (!registered) throw new Error("the plugin registered no handler");
const { name, handler, options } = registered;

const HOOKS = {
  before_tool: "before_tool",
  after_tool: "after_tool",
  before_model: "before_model",
  on_input: "input",
  on_stop: "stop",
  on_event: "event",
};
const runs = new Map(); // run_id -> RunInfo
const running = new Map(); // request id -> AbortController
const blocks = (content) => (content ?? []).filter((b) => b.type === "text").map((b) => b.text);

function toolResult(out) {
  if (typeof out === "string") return { content: [{ type: "text", text: out }] };
  const content = out.content ?? [{ type: "text", text: out.text ?? "" }];
  return { content, details: out.details ?? null, is_error: out.is_error === true };
}

async function handle(method, params, signal) {
  const run = runs.get(params.run_id) ?? {};
  const call = () => ({
    ...run,
    tool: params.call.name,
    call_id: params.call.id,
    args: params.call.arguments,
    user_request: params.user_request ?? null,
    latest_user_text: params.latest_user_text ?? null,
    signal,
  });
  switch (method) {
    case "initialize":
      return {
        protocol: 1,
        name,
        hooks: Object.entries(HOOKS)
          .filter(([key]) => typeof handler[key] === "function")
          .map(([, hook]) => hook),
        messages: options.messages === true,
      };
    case "run/start": {
      const { run_id, label, depth, delegated_by, parent_run_id } = params;
      const info = { run_id, label, depth, delegated_by, parent_run_id };
      runs.set(run_id, info);
      const tools = (await handler.tools?.({ ...info, signal })) ?? [];
      return { tools };
    }
    case "run/end":
      await handler.finish?.({ ...run, end: params.outcome, reason: params.reason ?? undefined, stop_reason: null, signal });
      runs.delete(params.run_id);
      return {};
    case "tool/call":
      return toolResult(await handler.call_tool(call()));
    case "before_tool": {
      const verdict = await handler.before_tool(call());
      if (verdict?.deny !== undefined) return { decision: "deny", reason: verdict.deny };
      if (verdict?.args !== undefined) return { decision: "modify", arguments: verdict.args };
      return { decision: "allow" };
    }
    case "after_tool": {
      const output = { ...params.output, text: blocks(params.output.content).join(""), details: null };
      const edit = await handler.after_tool(call(), output);
      if (edit?.content !== undefined) return { content: edit.content };
      if (edit?.text !== undefined) return { content: [{ type: "text", text: edit.text }] };
      return {};
    }
    case "before_model": {
      const verdict = await handler.before_model({ ...run, ...params, latest_user_text: null, signal });
      if (typeof verdict === "string") return { decision: "note", text: verdict };
      if (verdict?.note !== undefined) return { decision: "note", text: verdict.note };
      if (verdict?.stop !== undefined) return { decision: "stop", reason: verdict.stop };
      return { decision: "continue" };
    }
    case "input": {
      const verdict = await handler.on_input({ ...run, text: params.text, signal });
      return verdict?.reject !== undefined ? { decision: "reject", reason: verdict.reject } : { decision: "pass" };
    }
    case "stop": {
      const verdict = await handler.on_stop({ ...run, ...params, signal });
      if (verdict?.continue !== undefined) return { decision: "continue", text: verdict.continue };
      if (verdict?.fail !== undefined) return { decision: "fail", reason: verdict.fail };
      return { decision: "accept" };
    }
    default:
      throw new Error(`unknown method ${method}`);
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
    if (method === "cancel") running.get(params.id)?.abort();
    return; // events: not mapped in this spike
  }
  const abort = new AbortController();
  running.set(id, abort);
  try {
    send({ id, result: await handle(method, params, abort.signal) });
  } catch (error) {
    send({ id, error: { code: -32000, message: String(error?.message ?? error) } });
  } finally {
    running.delete(id);
  }
});
lines.on("close", async () => {
  for (const cleanup of cleanups.reverse()) await cleanup?.();
  process.exit(0);
});

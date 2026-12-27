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
// At a URL (a Worker's `fetch`, Deno, Bun; for Node see serve-http.mjs):
//
//   import { httpPlugin } from "./yoagent-plugin.mjs";
//   export default { fetch: httpPlugin({ name: "policy", hooks: { ... } }) };
//
// On Cloudflare, serve it from a Durable Object's `fetch` instead. Sessions
// are kept in memory and the answer to a host call is a request of its
// own: a plain Worker ends a response that waits for another request, and
// spreads requests over instances that do not share the session.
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
 *   `ctx` is `{ runId, callId, signal, host }`; `signal` aborts when the
 *   host gives up on the call.
 * - `hooks`: any of `input`, `beforeModel`, `beforeTool`, `afterTool`,
 *   `stop`, each `(params, { signal, host }) => answer`, and `event`, which
 *   gets `(params)` and answers nothing.
 * - `host` (in both): `host.functions` lists the host functions this plugin
 *   was granted; `await host.call(name, args, { source }?)` calls one and
 *   returns its result, or throws what the host answered (`error.code`).
 * - `onInitialize(params)`: sees what the host said when it started the
 *   plugin (`host`, `tools_only`). Throw to refuse to start.
 * - `onRunStart(params)` may return `{ tools }` for that run alone;
 *   `onRunEnd(params)`.
 * - `events`: the event types to receive (all, when left out).
 */
export function createPlugin(
  {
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
  },
  // `toHost(message)`: where this plugin's own requests go when the host is
  // not handed to `send` (a child process: standard output).
  { toHost: requestHost } = {},
) {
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
  let granted = []; // the host functions the host said this plugin may call
  const hostCalls = new Map(); // own request id -> { resolve }
  let hostCallCount = 0;

  /** The `host` a hook or tool gets while it answers the request `during`. */
  function hostFor(during, runId, host) {
    return {
      functions: granted,
      async call(name, args = {}, { source } = {}) {
        const id = `h${++hostCallCount}`;
        const params = { name, arguments: args, during, run_id: runId, source };
        const request = { id, method: "host/call", params };
        let reply;
        if (host && typeof host.send === "function") {
          reply = await host.send(request);
        } else if (requestHost) {
          reply = await new Promise((resolve) => {
            hostCalls.set(id, { resolve });
            requestHost(request);
          });
        } else {
          throw new Error("this plugin has no way to call its host");
        }
        if (reply?.error || !reply || typeof reply.result !== "object") {
          const error = new Error(String(reply?.error?.message ?? "the host answered nothing usable"));
          error.code = reply?.error?.code ?? -32603;
          throw error;
        }
        return reply.result;
      },
    };
  }

  async function handle(method, params, signal, host) {
    switch (method) {
      case "initialize":
        if (!Number.isInteger(params.protocol) || params.protocol < PROTOCOL) {
          throw new Error(`the host speaks protocol ${params.protocol}, this plugin ${PROTOCOL}`);
        }
        granted = Array.isArray(params.host_functions) ? params.host_functions.filter((n) => typeof n === "string") : [];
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
        const ctx = { runId: params.run_id, callId: call.id, signal, host };
        return toolResult(await tool.execute(call.arguments, ctx));
      }
      default: {
        const hook = method === "event" ? undefined : byMethod.get(method);
        if (!hook) throw new ProtocolError(-32601, `unknown method ${method}`);
        return (await hook(params, { signal, host })) ?? {};
      }
    }
  }

  /**
   * One message in; its reply out, or nothing. Never throws. `host`, when
   * the caller hands one over, is an object whose `send(message)` takes
   * this plugin's own requests (its host calls).
   */
  async function send(message, host) {
    if (message === null || typeof message !== "object" || Array.isArray(message)) return;
    const { id, method } = message;
    const isRequest = typeof id === "number" || typeof id === "string";
    if (typeof method !== "string") {
      // With a `result` or an `error` it is a reply to a request of this
      // plugin's own (a host call), not a broken request.
      if (isRequest && ("result" in message || "error" in message)) {
        const waiting = hostCalls.get(id);
        hostCalls.delete(id);
        waiting?.resolve(message);
        return;
      }
      if (isRequest) return { id, error: { code: -32600, message: "a request has a method" } };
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
      const result = await handle(method, params, abort.signal, hostFor(id, params.run_id, host));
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

// Sessions kept at once by `httpPlugin`; the oldest goes first.
const MAX_SESSIONS = 1024;

/**
 * A plugin at a URL (PROTOCOL.md, "HTTP"): returns `fetch(request)`, which
 * takes a web `Request` and resolves to a `Response`. Use it as a Worker's
 * `fetch`, with Deno or Bun, or behind Node's server (serve-http.mjs).
 *
 * Each `initialize` starts a plugin of its own (`createPlugin(definition)`)
 * under a session id the host sends back with every later message, so
 * several hosts do not share a run's tools or its granted host functions.
 * The sessions live in this function's memory: where requests may reach
 * different instances (Workers), put it where one instance answers them
 * all (a Durable Object).
 */
export function httpPlugin(definition) {
  const sessions = new Map(); // id -> { plugin, hostCalls: Map(id -> resolve) }
  const encoder = new TextEncoder();
  const encode = (message) => encoder.encode(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  const empty = (status, headers) => new Response(null, { status, headers });
  const isId = (id) => typeof id === "number" || typeof id === "string";
  const over = (why) => ({ error: { code: -32800, message: why } });
  // A reply that cannot be written as JSON (a BigInt, a cycle) is the
  // plugin's error, said to the host rather than left as silence.
  const writable = (answer) => {
    try {
      JSON.stringify(answer);
      return answer;
    } catch (error) {
      return { id: answer.id, error: { code: -32000, message: `the answer is not JSON: ${error?.message ?? error}` } };
    }
  };
  // A session that ends answers the calls its plugin still has open: a
  // handler never waits for a host that is gone.
  const end = (id, why) => {
    const session = sessions.get(id);
    if (!session) return;
    sessions.delete(id);
    for (const resolve of session.hostCalls.values()) resolve(over(why));
    session.hostCalls.clear();
  };

  return async function fetch(request) {
    const named = request.headers.get("yoagent-plugin-session");
    if (request.method === "DELETE") {
      end(named, "the host ended the session");
      return empty(204);
    }
    if (request.method !== "POST") return empty(405, { allow: "POST, DELETE" });
    let message;
    try {
      message = await request.json();
    } catch {
      return empty(400);
    }
    if (message === null || typeof message !== "object" || Array.isArray(message)) return empty(400);

    const isRequest = isId(message.id) && typeof message.method === "string";
    let sessionId = named;
    let session;
    if (isRequest && message.method === "initialize") {
      sessionId = crypto.randomUUID();
      session = { plugin: createPlugin(definition), hostCalls: new Map() };
      sessions.set(sessionId, session);
      if (sessions.size > MAX_SESSIONS) {
        log(`more than ${MAX_SESSIONS} sessions are open: the oldest is ended`, "warn");
        end(sessions.keys().next().value, "the session was ended to make room for newer ones");
      }
    } else {
      session = sessions.get(named);
      if (!session) return empty(404);
    }

    if (!isRequest) {
      if (typeof message.method !== "string" && isId(message.id) && ("result" in message || "error" in message)) {
        // The host's answer to one of this plugin's own requests.
        const resolve = session.hostCalls.get(message.id);
        session.hostCalls.delete(message.id);
        resolve?.(message);
      } else {
        await session.plugin.send(message);
      }
      return empty(202);
    }

    // The plugin's own requests go out as lines of the response, which is
    // then a stream; a plugin that asks nothing answers with plain JSON.
    let controller = null;
    const early = [];
    const open = new Set(); // this request's host calls not yet answered
    let finished = false; // answered, or the host hung up
    let asked;
    const asks = new Promise((resolve) => (asked = resolve));
    const host = {
      send(own) {
        // Nothing reads this response any more: the call cannot be asked.
        if (finished) return Promise.resolve(over("the request this call belongs to is over"));
        return new Promise((resolve) => {
          open.add(own.id);
          session.hostCalls.set(own.id, (answer) => {
            open.delete(own.id);
            resolve(answer);
          });
          if (controller) controller.enqueue(encode(own));
          else early.push(encode(own));
          asked();
        });
      },
    };
    const finish = (why) => {
      finished = true;
      for (const id of [...open]) {
        const resolve = session.hostCalls.get(id);
        session.hostCalls.delete(id);
        resolve?.(over(why));
      }
    };
    const reply = session.plugin.send(message, host).then(writable);
    const headers = message.method === "initialize" ? { "yoagent-plugin-session": sessionId } : {};
    const first = await Promise.race([reply.then((answer) => ({ answer })), asks.then(() => ({}))]);
    if (first.answer) {
      finish("the request this call belongs to is over");
      if (message.method === "initialize" && first.answer.error) end(sessionId, "the plugin did not start");
      return new Response(JSON.stringify({ jsonrpc: "2.0", ...first.answer }), {
        status: 200,
        headers: { "content-type": "application/json", ...headers },
      });
    }
    const body = new ReadableStream({
      start(stream) {
        controller = stream;
        for (const sent of early) stream.enqueue(sent);
        reply.then((answer) => {
          if (finished) return; // the host hung up: nobody reads the answer
          finish("the request this call belongs to is over");
          stream.enqueue(encode(answer));
          stream.close();
        });
      },
      cancel() {
        // The host hung up: it gave up on this request.
        controller = { enqueue() {} };
        finish("the host gave up on the request this call belongs to");
        session.plugin.send({ method: "cancel", params: { id: message.id } });
      },
    });
    return new Response(body, { status: 200, headers: { "content-type": "application/x-ndjson", ...headers } });
  };
}

/**
 * Run this process as a plugin: `createPlugin` behind standard input and
 * output, one JSON message per line.
 */
export function definePlugin(definition) {
  const write = (message) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  const plugin = createPlugin(definition, { toHost: write });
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

// The SDK as an object (PROTOCOL.md, "Object"): `createPlugin(...).send`.
// Run with `node --test sdk/node/`.
import assert from "node:assert/strict";
import { test } from "node:test";

import { createPlugin } from "./yoagent-plugin.mjs";

const hello = { id: 0, method: "initialize", params: { protocol: 1, host: { name: "test" } } };

function policy() {
  let cancelled = 0;
  const plugin = createPlugin({
    name: "policy",
    hooks: {
      beforeTool: ({ call }) =>
        call.name === "bash" ? { decision: "deny", reason: "no shell" } : { decision: "allow" },
      afterTool: () => undefined,
      event: () => {
        throw new Error("an observer that throws");
      },
    },
    tools: [
      {
        name: "wait",
        description: "Wait until cancelled",
        execute: (_args, { signal }) =>
          new Promise((resolve) =>
            signal.addEventListener("abort", () => {
              cancelled += 1;
              resolve("cancelled");
            }),
          ),
      },
    ],
  });
  return { plugin, cancelled: () => cancelled };
}

test("a request resolves to its reply, with its id", async () => {
  const { plugin } = policy();
  const reply = await plugin.send(hello);
  assert.equal(reply.id, 0);
  assert.equal(reply.result.protocol, 1);
  assert.deepEqual(reply.result.hooks, ["before_tool", "after_tool", "event"]);
  assert.equal("jsonrpc" in reply, false);

  const call = { id: "c", name: "bash", arguments: {} };
  const judged = await plugin.send({ id: 1, method: "before_tool", params: { run_id: "r", call } });
  assert.deepEqual(judged, { id: 1, result: { decision: "deny", reason: "no shell" } });
});

test("a hook that answers nothing answers {}", async () => {
  const { plugin } = policy();
  const reply = await plugin.send({ id: 2, method: "after_tool", params: { run_id: "r" } });
  assert.deepEqual(reply, { id: 2, result: {} });
});

test("an error is a reply, not a throw", async () => {
  const { plugin } = policy();
  const unknown = await plugin.send({ id: 3, method: "stop", params: {} });
  assert.equal(unknown.error.code, -32601);
  const broken = await plugin.send({ id: 4, params: {} });
  assert.equal(broken.error.code, -32600);
});

test("a notification resolves to nothing, whatever it does", async () => {
  const { plugin } = policy();
  assert.equal(await plugin.send({ method: "event", params: { run_id: "r", event: {} } }), undefined);
  assert.equal(await plugin.send({ method: "unknown", params: {} }), undefined);
  assert.equal(await plugin.send({ id: 9, error: { code: -32601, message: "a reply" } }), undefined);
  assert.equal(await plugin.send(null), undefined);
});

test("requests overlap, and cancel reaches the one it names", async () => {
  const { plugin, cancelled } = policy();
  const call = { id: "c", name: "wait", arguments: {} };
  const waiting = plugin.send({ id: 5, method: "tool/call", params: { run_id: "r", call } });
  const other = await plugin.send({ id: 6, method: "after_tool", params: { run_id: "r" } });
  assert.deepEqual(other, { id: 6, result: {} });
  await plugin.send({ method: "cancel", params: { id: 6 } });
  assert.equal(cancelled(), 0);
  await plugin.send({ method: "cancel", params: { id: 5 } });
  const reply = await waiting;
  assert.equal(reply.id, 5);
  assert.equal(cancelled(), 1);
});

// The same plugin at a URL: `httpPlugin` takes web Requests.
import { httpPlugin } from "./yoagent-plugin.mjs";

const post = (body, session) =>
  new Request("http://plugin.test/", {
    method: "POST",
    headers: { "content-type": "application/json", ...(session ? { "yoagent-plugin-session": session } : {}) },
    body: JSON.stringify(body),
  });

test("httpPlugin answers over HTTP, one plugin per session", async () => {
  const fetch = httpPlugin({
    name: "at-a-url",
    hooks: { beforeTool: () => ({ decision: "allow" }) },
    tools: [
      {
        name: "ask",
        description: "Ask the host",
        execute: async (_args, { host }) => (await host.call("echo", { text: "hi" })).text,
      },
    ],
  });

  const started = await fetch(post({ jsonrpc: "2.0", id: 7, method: "initialize", params: { protocol: 1, host_functions: ["echo"] } }));
  assert.equal(started.status, 200);
  const session = started.headers.get("yoagent-plugin-session");
  assert.ok(session);
  assert.equal((await started.json()).result.name, "at-a-url");

  // A request that asks nothing is answered as plain JSON.
  const judged = await fetch(post({ jsonrpc: "2.0", id: 8, method: "before_tool", params: { call: {} } }, session));
  assert.match(judged.headers.get("content-type"), /^application\/json/);
  assert.deepEqual(await judged.json(), { jsonrpc: "2.0", id: 8, result: { decision: "allow" } });

  // One that calls the host streams: its own request first, then, once the
  // host has posted the answer, the reply.
  const asking = await fetch(
    post({ jsonrpc: "2.0", id: 9, method: "tool/call", params: { call: { id: "c1", name: "ask", arguments: {} } } }, session),
  );
  assert.match(asking.headers.get("content-type"), /^application\/x-ndjson/);
  const reader = asking.body.getReader();
  const decoder = new TextDecoder();
  const own = JSON.parse(decoder.decode((await reader.read()).value));
  assert.equal(own.method, "host/call");
  assert.equal(own.params.during, 9);
  const taken = await fetch(post({ jsonrpc: "2.0", id: own.id, result: { text: "HI" } }, session));
  assert.equal(taken.status, 202);
  const reply = JSON.parse(decoder.decode((await reader.read()).value));
  assert.deepEqual(reply.result.content, [{ type: "text", text: "HI" }]);
  assert.equal((await reader.read()).done, true);

  // Without its session, or after it ended, the plugin is not there.
  assert.equal((await fetch(post({ jsonrpc: "2.0", id: 10, method: "before_tool", params: {} }))).status, 404);
  assert.equal((await fetch(new Request("http://plugin.test/", { method: "DELETE", headers: { "yoagent-plugin-session": session } }))).status, 204);
  assert.equal((await fetch(post({ jsonrpc: "2.0", id: 11, method: "before_tool", params: {} }, session))).status, 404);
  assert.equal((await fetch(new Request("http://plugin.test/"))).status, 405);
});

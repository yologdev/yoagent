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

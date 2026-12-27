// Runs the example on the local Workers runtime (workerd, through
// Miniflare) and checks what each route answers. See README.md.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import { Miniflare } from "miniflare";

const here = new URL(".", import.meta.url);
const text = (path) => readFileSync(new URL(path, here), "utf8");
const sdk = { type: "ESModule", path: "yoagent-plugin.mjs", contents: text("../../../yoagent-plugins/sdk/node/yoagent-plugin.mjs") };
const policy = { type: "ESModule", path: "policy.mjs", contents: text("worker/policy.mjs") };

const mf = new Miniflare({
  workers: [
    {
      name: "agent",
      compatibilityDate: "2026-06-01",
      modules: [
        { type: "ESModule", path: "index.mjs", contents: text("worker/index.mjs") },
        { type: "ESModule", path: "pkg/plugin_worker.js", contents: text("worker/pkg/plugin_worker.js") },
        { type: "CompiledWasm", path: "pkg/plugin_worker_bg.wasm", contents: readFileSync(new URL("worker/pkg/plugin_worker_bg.wasm", here)) },
        policy,
        sdk,
        { type: "Text", path: "pkg/policy.txt", contents: policy.contents },
        { type: "Text", path: "pkg/yoagent-plugin.txt", contents: sdk.contents },
      ],
      workerLoaders: { LOADER: {} },
      // What the agent's Worker fetches goes to the policy Worker, whose
      // `fetch` serves the plugin: `/url` below reaches it that way.
      outboundService: "policy",
      serviceBindings: { POLICY: { name: "policy", entrypoint: "Policy" } },
      durableObjects: { STATEFUL: { className: "StatefulPolicy", scriptName: "policy" } },
    },
    {
      name: "policy",
      compatibilityDate: "2026-06-01",
      modules: [{ ...policy, path: "index.mjs" }, sdk],
      durableObjects: { STATEFUL: "StatefulPolicy" },
    },
  ],
});

const expected = {
  plugin: "no-deletes",
  hooks: ["before_tool"],
  tools: [
    { name: "delete_note", text: "Tool call denied: no-deletes asked, and nobody confirmed delete_note", is_error: true },
    { name: "list_notes", text: "list_notes ran", is_error: false },
  ],
};
try {
  for (const route of ["/local", "/service", "/durable", "/dynamic", "/url?at=http://policy.example/plugin"]) {
    const response = await mf.dispatchFetch(`http://agent${route}`);
    const body = await response.json();
    assert.deepEqual(body, expected, `${route}: ${JSON.stringify(body)}`);
    console.log(`ok    ${route}: delete_note denied, list_notes ran`);
  }
  // Something that is no plugin is refused, not run without a policy.
  const none = await (await mf.dispatchFetch("http://agent/none")).json();
  assert.match(none.error ?? "", /send/, JSON.stringify(none));
  console.log(`ok    /none: ${none.error}`);
} finally {
  await mf.dispose();
}

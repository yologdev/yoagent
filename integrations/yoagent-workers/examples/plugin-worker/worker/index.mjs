// The agent's Worker. `/local` uses a plugin object made here, `/service`
// one behind a service binding, `/durable` one in a Durable Object.
import init, { run } from "./pkg/plugin_worker.js";
import wasm from "./pkg/plugin_worker_bg.wasm";
import { noDeletes } from "./policy.mjs";

let started;

export default {
  async fetch(request, env) {
    started ??= init({ module_or_path: wasm });
    await started;
    const where = new URL(request.url).pathname;
    const plugin =
      where === "/service"
        ? env.POLICY
        : where === "/durable"
          ? env.STATEFUL.get(env.STATEFUL.idFromName("policy"))
          : where === "/none"
            ? {}
            : noDeletes();
    try {
      return new Response(await run(plugin), { headers: { "content-type": "application/json" } });
    } catch (error) {
      return Response.json({ error: String(error?.message ?? error) }, { status: 500 });
    }
  },
};

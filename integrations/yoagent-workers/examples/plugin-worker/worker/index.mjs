// The agent's Worker. `/local` uses a plugin object made here, `/service`
// one behind a service binding, `/durable` one in a Durable Object,
// `/dynamic` one in a Worker loaded at run time from source text, and
// `/url?at=<URL>` one served at a URL.
import init, { run, run_url } from "./pkg/plugin_worker.js";
import wasm from "./pkg/plugin_worker_bg.wasm";
import { noDeletes } from "./policy.mjs";
// The same two files as text, for the Worker loaded at run time.
import policySource from "./pkg/policy.txt";
import sdkSource from "./pkg/yoagent-plugin.txt";

/**
 * The policy in a Worker of its own, made from source text when asked for:
 * a sandbox for a plugin the host did not write. It can reach nothing but
 * what it is handed (no network: `globalOutbound: null`).
 */
function loaded(env) {
  const worker = env.LOADER.load({
    compatibilityDate: "2026-06-01",
    mainModule: "policy.mjs",
    // The type is said outright: a bare string must be named `.js`.
    modules: { "policy.mjs": { js: policySource }, "yoagent-plugin.mjs": { js: sdkSource } },
    globalOutbound: null,
  });
  return worker.getEntrypoint("Policy");
}

let started;

export default {
  async fetch(request, env) {
    started ??= init({ module_or_path: wasm });
    await started;
    const { pathname: where, searchParams } = new URL(request.url);
    const json = (text) => new Response(text, { headers: { "content-type": "application/json" } });
    try {
      if (where === "/url") {
        const at = searchParams.get("at");
        if (!at) throw new Error("say where the plugin is: /url?at=<its URL>");
        return json(await run_url(at));
      }
      const plugin =
        where === "/service"
          ? env.POLICY
          : where === "/durable"
            ? env.STATEFUL.get(env.STATEFUL.idFromName("policy"))
            : where === "/dynamic"
              ? loaded(env)
              : where === "/none"
                ? {}
                : noDeletes();
      return json(await run(plugin));
    } catch (error) {
      return Response.json({ error: String(error?.message ?? error) }, { status: 500 });
    }
  },
};

// The plugin, four ways: the same definition as an object in this Worker,
// behind a service binding, inside a Durable Object, and at this Worker's
// URL.
import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";

import { createPlugin, httpPlugin } from "./yoagent-plugin.mjs";

/**
 * A policy: a delete needs the host's word. It asks the host function
 * `confirm`, which the agent's side grants and answers.
 */
const definition = {
  name: "no-deletes",
  hooks: {
    beforeTool: async ({ call }, { host }) => {
      if (!call.name.startsWith("delete")) return { decision: "allow" };
      const { allowed, why } = await host.call("confirm", { tool: call.name });
      return allowed ? { decision: "allow" } : { decision: "deny", reason: why };
    },
  },
};

export function noDeletes() {
  return createPlugin(definition);
}

/**
 * For a service binding. The runtime starts an entry point for each call,
 * so only a plugin that keeps nothing between messages belongs here.
 */
export class Policy extends WorkerEntrypoint {
  send(message, host) {
    return noDeletes().send(message, host);
  }
}

/** For a Durable Object: one plugin object for every message. */
export class StatefulPolicy extends DurableObject {
  plugin = noDeletes();

  send(message, host) {
    return this.plugin.send(message, host);
  }
}

/**
 * For a URL: the protocol's HTTP carrier. What the plugin keeps between
 * messages lives in this isolate; a plugin that must not lose it belongs
 * in a Durable Object.
 */
export default { fetch: httpPlugin(definition) };

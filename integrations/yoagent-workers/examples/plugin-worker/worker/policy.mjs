// The plugin, three ways: the same definition as an object in this Worker,
// behind a service binding, and inside a Durable Object.
import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";

import { createPlugin } from "./yoagent-plugin.mjs";

/**
 * A policy: a delete needs the host's word. It asks the host function
 * `confirm`, which the agent's side grants and answers.
 */
export function noDeletes() {
  return createPlugin({
    name: "no-deletes",
    hooks: {
      beforeTool: async ({ call }, { host }) => {
        if (!call.name.startsWith("delete")) return { decision: "allow" };
        const { allowed, why } = await host.call("confirm", { tool: call.name });
        return allowed ? { decision: "allow" } : { decision: "deny", reason: why };
      },
    },
  });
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

export default {
  fetch() {
    return new Response("the policy Worker answers through its bindings\n");
  },
};

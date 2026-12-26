// The plugin, three ways: the same definition as an object in this Worker,
// behind a service binding, and inside a Durable Object.
import { DurableObject, WorkerEntrypoint } from "cloudflare:workers";

import { createPlugin } from "./yoagent-plugin.mjs";

/** A policy: nothing is deleted. */
export function noDeletes() {
  return createPlugin({
    name: "no-deletes",
    hooks: {
      beforeTool: ({ call }) =>
        call.name.startsWith("delete")
          ? { decision: "deny", reason: "this agent may not delete" }
          : { decision: "allow" },
    },
  });
}

/**
 * For a service binding. The runtime starts an entry point for each call,
 * so only a plugin that keeps nothing between messages belongs here.
 */
export class Policy extends WorkerEntrypoint {
  send(message) {
    return noDeletes().send(message);
  }
}

/** For a Durable Object: one plugin object for every message. */
export class StatefulPolicy extends DurableObject {
  plugin = noDeletes();

  send(message) {
    return this.plugin.send(message);
  }
}

export default {
  fetch() {
    return new Response("the policy Worker answers through its bindings\n");
  },
};

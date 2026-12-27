// The plugin, four ways: the same definition as an object in this Worker,
// behind a service binding, inside a Durable Object, and at this Worker's
// URL (served by the Durable Object).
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

/**
 * For a Durable Object: one plugin object for every message. It also
 * serves the plugin over HTTP (`fetch`), for the Worker's URL below.
 */
export class StatefulPolicy extends DurableObject {
  plugin = noDeletes();
  http = httpPlugin(definition);

  send(message, host) {
    return this.plugin.send(message, host);
  }

  fetch(request) {
    return this.http(request);
  }
}

/**
 * For a URL: the protocol's HTTP carrier, handed to the Durable Object.
 * Over HTTP the answer to a host call, and a `cancel`, arrive as requests
 * of their own. A plain Worker ends a response that waits for another
 * request, and spreads requests over instances that do not share memory:
 * deployed, the waiting request ended without its reply. A Durable Object
 * is one object for all of them, and may wait.
 */
export default {
  fetch(request, env) {
    return env.STATEFUL.get(env.STATEFUL.idFromName("url")).fetch(request);
  },
};

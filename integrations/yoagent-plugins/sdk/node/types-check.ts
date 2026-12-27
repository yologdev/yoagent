import { definePlugin, httpPlugin, createPlugin, log, type PluginDefinition } from "yoagent-plugin";
import { serveHttp } from "yoagent-plugin/serve-http";

const definition: PluginDefinition = {
  name: "typed",
  filtersToolOutput: true,
  hooks: {
    beforeTool: ({ call }, { signal, host }) => {
      if (signal.aborted) return { decision: "deny", reason: "late" };
      return call.name === "x" ? { decision: "modify", arguments: {} } : { decision: "allow" };
    },
    afterTool: async ({ output }) => ({ content: output.content }),
    stop: ({ continues }) => (continues ? { decision: "accept" } : { decision: "continue", text: "more" }),
    event: (e) => log(e.event.type, "debug"),
  },
  tools: [{ name: "t", execute: async (_a, { host }) => (await host.call("f", {})).text as string }],
  onRunStart: () => ({ tools: [] }),
};
definePlugin(definition);
const handler: (r: Request) => Promise<Response> = httpPlugin(definition);
createPlugin(definition).send({ id: 1, method: "initialize", params: {} }).then((r) => r?.result);
serveHttp(definition, { port: 0 }).then((s) => s.address());
// @ts-expect-error a misspelt hook is a type error
const wrong: PluginDefinition = { name: "w", hooks: { beforeTol: () => ({ decision: "allow" }) } };
void handler; void wrong;

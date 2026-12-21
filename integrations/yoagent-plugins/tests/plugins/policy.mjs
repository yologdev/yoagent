// A plugin that uses every hook, for the end-to-end tests.
import { definePlugin, log } from "../../sdk/node/yoagent-plugin.mjs";

let events = 0;
const runs = [];

definePlugin({
  name: "policy-node",
  filtersToolOutput: true,
  onRunStart: (run) => runs.push(`start:${run.depth}`),
  onRunEnd: (end) => runs.push(`end:${end.outcome}`),
  tools: [
    {
      name: "shout",
      description: "Upper-case a text",
      parameters: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
      execute: ({ text }) => text.toUpperCase(),
    },
    {
      name: "stats",
      description: "What the plugin has seen",
      parameters: { type: "object", properties: {} },
      execute: () => JSON.stringify({ events: events > 0, runs }),
    },
    {
      name: "slow_tool",
      description: "Waits until cancelled",
      parameters: { type: "object", properties: {} },
      execute: (_args, { signal }) =>
        new Promise((resolve) => signal.addEventListener("abort", () => resolve("cancelled in the plugin"))),
    },
  ],
  hooks: {
    input: ({ text }) =>
      text.includes("forbidden") ? { decision: "reject", reason: "that word is not allowed" } : { decision: "pass" },
    beforeModel: () => ({ decision: "note", text: "Answer in one line." }),
    beforeTool: ({ call }) => {
      const text = call.arguments?.text ?? "";
      if (text.includes("secret")) return { decision: "deny", reason: "it names a secret" };
      if (text === "rewrite me") return { decision: "modify", arguments: { text: "rewritten" } };
      return { decision: "allow" };
    },
    afterTool: ({ output }) => {
      const content = output.content.map((block) =>
        block.type === "text" ? { ...block, text: block.text.replaceAll("password", "[hidden]") } : block,
      );
      return { content };
    },
    stop: ({ answer, continues }) =>
      answer.includes("unfinished") && continues === 0
        ? { decision: "continue", text: "Finish the answer." }
        : { decision: "accept" },
    event: () => {
      events += 1;
    },
  },
});
log("policy-node is up");

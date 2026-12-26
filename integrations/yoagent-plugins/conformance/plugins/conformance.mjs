// The conformance plugin (see ../README.md), written with the Node SDK.
import { definePlugin } from "../../sdk/node/yoagent-plugin.mjs";

const seen = { events: 0, runs_started: 0, runs_ended: 0, cancelled: 0 };
const noParameters = { type: "object", properties: {} };
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const definition = {
  name: "conformance",
  version: "1.0.0",
  filtersToolOutput: true,
  onRunStart: (run) => {
    seen.runs_started += 1;
    if (run.label === "none") return { tools: [] };
    if (run.label !== "tools") return {};
    return {
      tools: [{ name: "per_run", description: "A tool for this run alone", execute: () => "per run" }],
    };
  },
  onRunEnd: () => {
    seen.runs_ended += 1;
  },
  tools: [
    {
      name: "echo",
      description: "Answer the text it was given",
      parameters: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
      execute: ({ text }) => text,
    },
    {
      name: "fail",
      description: "Fail",
      parameters: noParameters,
      execute: () => {
        throw new Error("this tool always fails");
      },
    },
    {
      name: "refuse",
      description: "Answer an error the model reads",
      parameters: noParameters,
      execute: () => ({ content: [{ type: "text", text: "refused" }], is_error: true }),
    },
    {
      name: "wait",
      description: "Wait until the host cancels the call",
      parameters: noParameters,
      execute: (_args, { signal }) =>
        new Promise((resolve) =>
          signal.addEventListener("abort", () => {
            seen.cancelled += 1;
            resolve("cancelled");
          }),
        ),
    },
    {
      name: "ask_host",
      description: "Call the host function `echo` and answer what it said",
      parameters: { type: "object", properties: { text: { type: "string" } } },
      execute: async ({ text }, { host }) => {
        try {
          return (await host.call("echo", { text })).text;
        } catch (error) {
          return { content: [{ type: "text", text: `${error.code}: ${error.message}` }], is_error: true };
        }
      },
    },
    {
      name: "seen",
      description: "What the plugin has counted",
      parameters: {
        type: "object",
        properties: { wait_for_cancelled: { type: "integer" }, wait_for_events: { type: "integer" } },
      },
      execute: async (args) => {
        const enough = () =>
          seen.cancelled >= (args?.wait_for_cancelled ?? 0) && seen.events >= (args?.wait_for_events ?? 0);
        while (!enough()) await sleep(5);
        return { content: [{ type: "text", text: JSON.stringify(seen) }], details: { ...seen } };
      },
    },
  ],
  hooks: {
    input: ({ text }) =>
      text.includes("reject") ? { decision: "reject", reason: "rejected" } : { decision: "pass" },
    beforeModel: ({ model }) => ({ decision: "note", text: `model:${model}` }),
    beforeTool: ({ call }) => {
      const args = call.arguments ?? {};
      if (args.throw) throw new Error("this call makes the hook fail");
      if (args.deny) return { decision: "deny", reason: "denied" };
      if (args.rewrite) return { decision: "modify", arguments: { rewritten: true } };
      return { decision: "allow" };
    },
    afterTool: ({ output }) => {
      const hasSecret = (block) => block.type === "text" && block.text.includes("secret");
      if (!output.content.some(hasSecret)) return {};
      return {
        content: output.content.map((block) =>
          block.type === "text" ? { ...block, text: block.text.replaceAll("secret", "[redacted]") } : block,
        ),
      };
    },
    stop: ({ answer, continues }) =>
      answer.includes("unfinished") && continues === 0
        ? { decision: "continue", text: "finish" }
        : { decision: "accept" },
    event: () => {
      seen.events += 1;
    },
  },
};

// `--http`: served at a URL (the port is printed), else a child process.
if (process.argv.includes("--http")) {
  const { serveHttp } = await import("../../sdk/node/serve-http.mjs");
  const server = await serveHttp(definition, { port: 0 });
  console.log(server.address().port);
} else {
  definePlugin(definition);
}

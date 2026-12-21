// A policy that fails in the way its first argument names.
import { definePlugin } from "../../sdk/node/yoagent-plugin.mjs";

const how = process.argv[2];
definePlugin({
  name: `broken-${how}`,
  hooks: {
    beforeTool: () => {
      if (how === "exit") process.exit(3);
      if (how === "throw") throw new Error("the policy file is missing");
      if (how === "garbage") return { decision: "maybe" };
      return new Promise(() => {}); // "hang": never answers
    },
  },
});

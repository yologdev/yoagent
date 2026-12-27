import type { Server } from "node:http";
import type { PluginDefinition } from "./yoagent-plugin.mjs";

/** Serve a plugin over HTTP with Node's server; resolves once it listens. */
export function serveHttp(definition: PluginDefinition, options?: { port?: number; hostname?: string }): Promise<Server>;

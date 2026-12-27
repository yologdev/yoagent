// yoagent plugin SDK for JavaScript: a plugin served over HTTP by Node.
//
//   import { serveHttp } from "./serve-http.mjs";
//   const server = await serveHttp({ name: "policy", hooks: { ... } }, { port: 8787 });
//
// The protocol's "HTTP" carrier (PROTOCOL.md). The handler itself is
// `httpPlugin` in yoagent-plugin.mjs, which needs nothing of Node; this file
// puts Node's own server in front of it.

import { createServer } from "node:http";

import { httpPlugin } from "./yoagent-plugin.mjs";

/**
 * Serve `definition` (as for `createPlugin`) at `http://hostname:port/`,
 * any path. Resolves to Node's server once it listens; with `port: 0` the
 * system picks one (`server.address().port`).
 *
 * It listens on the loopback address unless told otherwise, and checks no
 * credentials: put it behind something that does before it is reachable
 * from elsewhere.
 */
export async function serveHttp(definition, { port = 0, hostname = "127.0.0.1" } = {}) {
  const handle = httpPlugin(definition);
  const server = createServer(async (incoming, outgoing) => {
    try {
      const chunks = [];
      for await (const chunk of incoming) chunks.push(chunk);
      const request = new Request(`http://${incoming.headers.host ?? "localhost"}${incoming.url}`, {
        method: incoming.method,
        headers: incoming.headers,
        body: incoming.method === "GET" || incoming.method === "HEAD" ? undefined : Buffer.concat(chunks),
      });
      const response = await handle(request);
      outgoing.writeHead(response.status, Object.fromEntries(response.headers));
      if (response.body) {
        const reader = response.body.getReader();
        // The host hung up: it gave up on this request.
        outgoing.on("close", () => reader.cancel().catch(() => {}));
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          outgoing.write(value);
        }
      }
      outgoing.end();
    } catch (error) {
      process.stderr.write(`yoagent plugin: ${error?.message ?? error}\n`);
      if (!outgoing.headersSent) outgoing.writeHead(500);
      outgoing.end();
    }
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(port, hostname, resolve);
  });
  return server;
}

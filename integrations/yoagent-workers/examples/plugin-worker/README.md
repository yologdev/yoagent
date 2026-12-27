# plugin-worker

A yoagent agent in a Cloudflare Worker whose tool calls are judged by a
plugin written in JavaScript. The plugin is a few lines
([`worker/policy.mjs`](worker/policy.mjs)): before a delete it asks the host
function `confirm`, which the agent's side grants and answers (here always
with no; a real host would ask a person).

The Worker ([`worker/index.mjs`](worker/index.mjs)) hands the plugin to the
agent ([`src/lib.rs`](src/lib.rs)) in five ways, one per route:

| Route | Where the plugin is | What the agent gets |
|---|---|---|
| `/local` | In the same Worker | The object `createPlugin` returns |
| `/service` | In another Worker | A service binding to its `Policy` entry point |
| `/durable` | In a Durable Object | Its stub |
| `/dynamic` | In a Worker loaded at run time from source text (a Dynamic Worker) | Its `Policy` entry point |
| `/url?at=<URL>` | Served at a URL (here the policy Worker's, answered by its Durable Object) | The URL |

The Rust side is the same line for the first four,
`yoagent_workers::plugin::connect(plugin)`, and
`Plugin::connect_http(url)` for the last.

The model is scripted (it asks for `delete_note`, then `list_notes`), so the
example needs no key and no account. Each route answers:

```json
{"plugin": "no-deletes", "hooks": ["before_tool"], "tools": [
  {"name": "delete_note", "text": "Tool call denied: no-deletes asked, and nobody confirmed delete_note", "is_error": true},
  {"name": "list_notes", "text": "list_notes ran", "is_error": false}]}
```

## Running it locally

On the Workers runtime (workerd), through Miniflare. The `wasm-bindgen`
command must be the version `Cargo.lock` resolved.

```bash
cargo build --target wasm32-unknown-unknown
version=$(cargo metadata --format-version 1 | jq -r '.packages[] | select(.name == "wasm-bindgen") | .version')
cargo install wasm-bindgen-cli --version "$version" --locked
wasm-bindgen --target web --out-dir worker/pkg target/wasm32-unknown-unknown/debug/plugin_worker.wasm
npm install
npm run check
```

`check.mjs` starts both Workers, calls each route and compares the answer.
For `/url` it sends what the agent's Worker fetches to the policy Worker,
so the plugin's URL needs no network. It also calls `/none`, which hands
the agent something that is no plugin: the agent refuses to start rather
than run without its policy.

Run this way on 2026-12-27 (Miniflare 4.20260730.0): all six pass. CI runs
it too.

## Deploying it

The two `wrangler.*.jsonc` files deploy the same Workers to Cloudflare.
Build for release (the debug build is too large), then copy the SDK next to
the Worker's code, and the two files the Dynamic Worker is made from as
text:

```bash
cargo build --release --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir worker/pkg target/wasm32-unknown-unknown/release/plugin_worker.wasm
cp ../../../yoagent-plugins/sdk/node/yoagent-plugin.mjs worker/yoagent-plugin.mjs
cp worker/yoagent-plugin.mjs worker/pkg/yoagent-plugin.txt
cp worker/policy.mjs worker/pkg/policy.txt
npx wrangler deploy -c wrangler.policy.jsonc   # first: the agent binds to it
npx wrangler deploy -c wrangler.agent.jsonc
```

Deployed this way on 2026-12-27 (wrangler 4.177, about 650 KiB compressed):
`/local`, `/service`, `/durable` and `/dynamic` each answered as above and
`/none` was refused, then both Workers were deleted.

`/url` was run deployed the same day, with two changes to the configs for
the run: the policy Worker public (`"workers_dev": true`, so it has a URL)
and the agent's Worker with the compatibility flag
`global_fetch_strictly_public` (so a fetch to another Worker of the same
account goes out as a public request). `/url?at=<the policy Worker's URL>`
answered as above, three times of three. A first try served the URL from
the policy Worker's own `fetch`: `initialize` worked, but the policy's host
call did not: the request that asked ended without its reply, so the agent
denied the call and stopped the run (the local runtime does not show
this). A separate probe Worker, run the same day, showed two causes. A response
that waits for a promise only another request can settle is ended by the
runtime (after 0.1 to 0.2 seconds, with status 200 and no further line;
three of three). And requests are spread over instances: the request
bringing the answer reached another instance than the waiting one five
times of five, and six plain requests saw at least four instances. Either
alone is enough. Served from the Durable Object, as
the example now does, it works. Right after a deploy, a route answered
`error code: 1042` for some seconds.

The agent's Worker is
public at its `workers.dev` address and checks no credentials: delete it
when done (`npx wrangler delete -c …`).

## Which way to choose

- **Same Worker:** the plugin is your own code, and you want it in
  TypeScript rather than Rust.
- **Service binding:** a policy shared by several Workers. The runtime
  starts the entry point anew for each message, so use it only for a plugin
  that keeps nothing between messages. A `cancel` reaches nothing there.
- **Dynamic Worker:** a plugin whose code the host did not write (a user's,
  a model's): it runs in a Worker of its own that reaches only what it is
  handed, with no network (`globalOutbound: null`). `env.LOADER.load` starts
  a new one per call, so like a service binding it keeps nothing between
  messages; `env.LOADER.get(id, …)` keeps one warm, and a Durable Object
  facet gives it state.
- **Durable Object:** a plugin that keeps state: its own tools per run,
  long tool calls the agent may cancel, counters across runs.
- **A URL:** a plugin that runs somewhere else altogether (another
  provider, a server, another language). It needs its own credentials
  (`HttpOptions::header`), since nothing but the URL ties it to the agent.
  A Worker that serves one does so from a Durable Object (see "Deploying
  it"); a session the
  server has lost is answered `404`, and the agent then treats the plugin
  as gone.

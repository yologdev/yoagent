# plugin-worker

A yoagent agent in a Cloudflare Worker whose tool calls are judged by a
plugin written in JavaScript. The plugin is a few lines
([`worker/policy.mjs`](worker/policy.mjs)): before a delete it asks the host
function `confirm`, which the agent's side grants and answers (here always
with no; a real host would ask a person).

The Worker ([`worker/index.mjs`](worker/index.mjs)) hands the plugin to the
agent ([`src/lib.rs`](src/lib.rs)) in three ways, one per route:

| Route | Where the plugin is | What the agent gets |
|---|---|---|
| `/local` | In the same Worker | The object `createPlugin` returns |
| `/service` | In another Worker | A service binding to its `Policy` entry point |
| `/durable` | In a Durable Object | Its stub |

The Rust side is the same line for all three:
`yoagent_workers::plugin::connect(plugin)`.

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
It also calls `/none`, which hands the agent something that is no plugin:
the agent refuses to start rather than run without its policy.

Run this way on 2026-12-26 (Miniflare 4.20260730.0): all four pass. It has
not been deployed to Cloudflare, and a Worker loaded at run time (a Dynamic
Worker) is not tried here.

## Which way to choose

- **Same Worker:** the plugin is your own code, and you want it in
  TypeScript rather than Rust.
- **Service binding:** a policy shared by several Workers. The runtime
  starts the entry point anew for each message, so use it only for a plugin
  that keeps nothing between messages. A `cancel` reaches nothing there.
- **Durable Object:** a plugin that keeps state: its own tools per run,
  long tool calls the agent may cancel, counters across runs.

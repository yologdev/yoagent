# yoagent-workers

Run [yoagent](https://crates.io/crates/yoagent) on Cloudflare Workers through
the Worker's own bindings.

yoagent-workers 0.6 adds plugins written in JavaScript (the `plugin` module)
and requires yoagent 0.28.5 or later with yoagent-plugins 0.1. 0.5 requires
yoagent 0.28, which bundles no prices: to price Clef, install your own table
(see below). 0.4 requires yoagent 0.27, and 0.3
requires yoagent 0.26 (requirement bumps, no code change). 0.2 requires
yoagent 0.25 (it reads `prices::global::pricing_enabled`; nothing is priced
by default from yoagent 0.25).
yoagent-workers 0.1 works with yoagent 0.24.

yoagent itself builds for `wasm32-unknown-unknown` (`default-features = false`)
and reaches every LLM provider over the Worker's `fetch` (see the
[WebAssembly & Cloudflare Workers guide](https://yologdev.github.io/yoagent/guides/wasm-workers.html)).
This crate adds what only a Worker has: the objects the Workers runtime hands
it in `env`, already authenticated as your account, so no API token is needed
(and, per Cloudflare, bindings are faster and less restricted than the REST
API). yoagent's core never depends on it.

| Module | Binding | Gives you |
|---|---|---|
| `ai` | Workers AI (`env.AI`) | Cloudflare's Clef decision models as a yoagent `DecisionModel` |
| `plugin` | any object with `send(message)`: an import, a service binding, a Durable Object stub | a [yoagent plugin](https://github.com/yologdev/yoagent/tree/main/integrations/yoagent-plugins) written in JavaScript as a yoagent `Extension` |

## Workers AI decision models: Clef

```toml
# wrangler.toml
[ai]
binding = "AI"
```

```toml
# Cargo.toml
[dependencies]
yoagent = { version = "0.28.5", default-features = false, features = ["decision"] }
yoagent-workers = "0.6"
```

Take both from the same source: crates.io for both as above, or git for both.
A crates.io `yoagent` next to a git `yoagent-workers` is two `yoagent` crates
whose types do not match.

```rust
// In a workers-rs fetch handler. `worker::Error` has no conversion from
// `DecisionError`, hence the `map_err`.
let clef = yoagent_workers::ai::clef(env.ai("AI")?);
let urgent = clef
    .noul("Checkout fails for every customer.", "Is this urgent?")
    .await
    .map_err(|e| worker::Error::RustError(e.to_string()))?;
```

`clef(..)` and `clef_flash(..)` take the binding as workers-rs's `Ai` or as
the raw `env.AI` `JsValue`, and return an ordinary `DecisionModel`: batched
questions and fallbacks (`.or(..)`) work, and it can be handed to an agent's
advisory hints, tool gate or input guard like any other decision model (the
tool gate has run live on the binding path, in the `clef-worker` example; the
advisory hints and input guard have not). Like every yoagent model they are
**unpriced unless the Worker installs a price table** before building them.
yoagent bundles no prices, so the table is yours:

```rust
use yoagent::provider::{prices::global, PriceTable};

// Example numbers, USD per million tokens: check Cloudflare's model pages
// and keep them current yourself.
let _ = global::install_override(PriceTable::from_json_str(r#"{
  "schema": 1, "providers": { "cloudflare": {
    "clef": { "input": 0.24, "output": 0.0 },
    "clef-flash": { "input": 0.09, "output": 0.0 } } } }"#)?);
```

They are then priced at the rate the table holds for `cloudflare/clef` /
`cloudflare/clef-flash` when they are built (a later price override does not
reprice them). A rate per token is the list price; Cloudflare bills in
neurons with a daily free allocation.

For another SystemOne model on Workers AI, or your own capabilities, retry
policy or price, use the backend directly:

```rust
use yoagent::decision::DecisionModel;
use yoagent_workers::ai::{AiBackend, CLEF};

let model = DecisionModel::from_backend(AiBackend::new(env.ai("AI")?, CLEF), "clef");
```

**A binding belongs to one request.** Build the decision model, and the agent
that uses it, inside the handler from that request's `env`.

**Errors.** What `env.AI.run` throws or rejects with is read for a leading
Workers AI error code, and classified like the REST API's:

| Binding error | `DecisionError` | Retried |
|---|---|---|
| `3040` out of capacity | `RateLimited` (429) | yes, `AiBackend::with_retry` (default 3, from 1 s) |
| `3036` daily free allocation used up | `Http` (429) | no |
| anything else | `Backend`, with the binding's message | no |

How the binding words its errors is not documented by Cloudflare, so the code
match is best effort. A value without a `run` method is `Invalid`, before
anything is called; a state over Clef's token limits is `Invalid` before the
binding runs. A `.or(..)` fallback applies to every failure.

Outside a Worker, or with an API token instead of a binding, use yoagent's own
`DecisionModel::clef(account_id)`, which calls the Workers AI REST API.

## Plugins written in JavaScript

A [yoagent plugin](https://github.com/yologdev/yoagent/tree/main/integrations/yoagent-plugins) is an extension whose hooks something
outside the agent answers: a policy that allows or denies each tool call, an
input check, an output filter, tools. In a Worker that something is a
JavaScript object with one function, `send(message)`. The plugin SDK's
`createPlugin` makes one:

```js
import { createPlugin } from "./yoagent-plugin.mjs";

export const policy = createPlugin({
  name: "no-shell",
  hooks: {
    beforeTool: ({ call }) =>
      call.name === "bash" ? { decision: "deny", reason: "no shell here" } : { decision: "allow" },
  },
});
```

```rust,ignore
// `policy` reaches Rust as a JsValue: an import, an argument, or `env.X`.
let plugin = yoagent_workers::plugin::connect(policy).await?.required();
let agent = Agent::from_provider(provider, config).with_extension(plugin);
```

`connect` takes anything that has `send`, so the plugin can also live
elsewhere: a service binding or a Durable Object stub whose class has a
`send(message)` method that hands the message to its `createPlugin` object.
Messages are JSON data and survive the copy.

A policy that cannot answer denies: an object that throws, rejects, or
answers something that is not the reply has not answered. A request the
agent gives up on (its time limit, a cancelled run) is cancelled at the
object.

A plugin can call back: `PluginOptions::new().host_function(name, f)` grants
it a function of the host's, and the plugin calls it with
`host.call(name, args)` from a hook or tool. The call crosses a service
binding and a Durable Object stub like any other.

A plugin keeps things between messages (a run's own tools, the requests a
cancel may name), so it must be the same object for every message. A
Durable Object is. A service binding's entry point is started anew for each
call: use it for a policy that judges each request on its own.

A plugin served at a URL needs no object: `Plugin::connect_http(url)`
(re-exported here with `HttpOptions`) works in a Worker, with the runtime's
`fetch` carrying the requests.

[`examples/plugin-worker`](examples/plugin-worker/) runs five ways (same
Worker, service binding, Durable Object, a Worker loaded at run time, a
URL) on the local Workers runtime, in CI too. The tests run under Node,
with objects written inline and with the SDK file itself. All five were
also run deployed to Cloudflare. A plugin served at a Worker's URL belongs
in a Durable Object: the example says why.

## Example

[`examples/clef-worker`](examples/clef-worker/) is a complete Worker, managed
with the Cloudflare CLI (`cf`): a yoagent agent on DeepSeek with two tools over
a set of notes, every tool call gated by Clef (`ToolGate`) through `env.AI`, so
a call Clef judges destructive and not requested is denied (a guardrail, not a
security boundary). About 392 KiB gzipped. It is type-checked and linted in CI,
and was run live once with `cf dev` against the real Workers AI binding
(2026-10-04): Clef allowed the read and the requested delete; see its README
for what was and was not observed.

## Testing

Everything here exists only on wasm32. The tests run under Node against fake
bindings (JavaScript objects whose `run` records its arguments):

```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version <the resolved wasm-bindgen> --locked
CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
  cargo test --target wasm32-unknown-unknown   # from this directory
```

Live: `clef(..)` has run against a real Workers AI binding once, through the
`clef-worker` example under `cf dev` (2026-10-04). `clef_flash(..)` and the
error-code mapping (3040, 3036) have only run against the fakes above.

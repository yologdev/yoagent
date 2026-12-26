# CLAUDE.md — yoagent-plugins

Guidance for Claude Code when working in `integrations/yoagent-plugins/`. The repository-wide guide is the root `CLAUDE.md`; this file holds what applies only to this crate.

## What it is

A yoagent `Extension` whose hooks run outside the agent's process: the loop asks a plugin a question at each hook and waits for the answer. It is to replace `yoagent-rutis` (kept until the last goal; do not migrate that crate to newer rutis meanwhile). Own crate, not a workspace member, `publish = false` until its first release (planned after the process carrier is hardened), `yoagent` by path + version with `default-features = false`.

Rules agreed for the design:

- A plugin can never do more than a Rust `Extension`; a new need goes into `Extension` first.
- One plugin = one `Extension`: ordering, required/advisory and combination are the loop's rules, never this crate's.
- A policy that cannot answer denies; an input check rejects; an output filter withholds.
- The protocol and this crate know no ecosystem (pi, DSH): those are built into plugins by the host (yobuild).
- Tool-only plugins should be MCP servers.

## Layout

- `PROTOCOL.md`: the protocol, version 1. Carrier-neutral except its "Carriers" section. "Host functions" is a draft outside version 1 that no code implements. Within a version only additions; both sides ignore unknown members.
- `src/carrier.rs`: `Carrier` (`request` — the caller gives up by **dropping the future**, which is the carrier's cue to send `cancel`; `notify`; `carries_notifications`; `attach(Arc<dyn FromPlugin>)`; `closed`), `CarrierError::{Closed, Failed, Plugin}` (`Closed`: gone for good; `Failed`: this request did not get through, the plugin may still be there — what the object carrier in `yoagent-workers` answers for a throw, a rejection or a wrong reply).
- `src/plugin.rs`: `Plugin` (the `Extension`), `PluginInfo::parse` (the `initialize` answer; a missing or mistyped `hooks`, a non-boolean flag, a flag without its hook or a non-list `events` is `PluginError::Invalid`; an unknown hook name is ignored with a `warn!` — a policy that mistypes its hooks must not be installed judging nothing; `tools_only` empties hooks and both flags), the private `ask` (biased `select!`: cancel, then the reply, then the limit; a result that is not an object is `CallError::Invalid`), `PluginRun` (`RunHooks`; a failure the return type cannot carry goes through `failed` → `take_failure`, not recorded once the run is cancelled), `PluginTool`. Content from a plugin is text and image blocks only (`content_from`). `after_tool` reads the whole answer before it edits the output (`content`, `is_error`, `details`). `tool/call` needs `content`, and `is_error` must be a boolean when given; `modify` needs non-null `arguments`; `note` and `continue` need a non-empty `text` (a refusal stands without its `reason`). A failed `run/start` (`Plugin::not_started`): an error for a required or filtering plugin or one without `input`/`before_tool`/`after_tool` (the loop fails the run, or leaves it out), else a `PluginRun` with `not_started` set, whose checks refuse and which sends nothing — never an error for an advisory policy, which the loop would leave out of the run, allowing everything. A cancelled `before_model` is `Continue`, not `Fail`. Timers are `yoagent::rt::sleep` (the file builds for wasm32).
- `src/process.rs` (`process` feature, not wasm32): `ProcessCarrier`. One writer task owns stdin, one reader task and the writer hold a `Weak`; both streams are read with `next_line` (`read_until(b'\n')`, lossy UTF-8: a bad byte never ends the read, and the stderr drain runs to EOF so the plugin cannot block on a full pipe); `close(why)` marks it gone and fails `pending` (first reason stands; called at stdout EOF and on a write error, so a plugin that closed its input is gone at once); `pending` and `closed` are taken in that lock order; the `GiveUp` drop guard sends `cancel {id}` only for a request still pending; `queued` counts lines not yet written and `notify` drops `event`s past `MAX_QUEUED_EVENTS` (1024). A plugin that stops reading without closing is not noticed (its requests time out). Dropping the carrier kills the process at once (`kill_on_drop`); no graceful close, no reaping after EOF, no process group, no exit reason: the hardening goal.
- `src/conformance.rs` (`process` feature): the runner for `conformance/cases.json` (subset matching, lists by containment unless `$exactly`, `$any`, `$absent`; each case a fresh process; at a case's end it closes the plugin's input and reads its output to the end, and any message left that is not a `log` or an answer to a request the case cancelled fails it). `examples/conformance.rs` is its command line.
- `conformance/`: `cases.json`, the contract of the conformance plugin (`README.md`), and that plugin in Node and Python.
- `sdk/node/yoagent-plugin.mjs`, `sdk/python/yoagent_plugin.py`: single-file SDKs. Python answers each request on its own thread. The JavaScript one is `createPlugin(definition) -> { send(message) }` (the protocol's "Object" carrier: one message in, its reply out, never throws; uses nothing of Node, so a Worker bundles it) and `definePlugin`, which is `createPlugin` behind stdin/stdout; `log` goes through the host only under `definePlugin`, else to the console. `sdk/node/object.test.mjs` (`node --test`, CI) checks the object form; `yoagent-workers`' `tests/plugin.rs` runs the same file through the Rust binding.

## Tests

- `tests/rules_test.rs`: the host's rules against a scripted in-memory `Carrier` (no process, no feature): each hook's ways of failing in both modes (`after_tool` also for a non-filtering plugin), what each request of a top-level run carries, an advisory `fail`, a failed `run/start` of a policy, an input check and a filter, `stop` at `before_model`, a cancelled run under a required plugin, unusable `initialize` answers, tools-only, events by type, time limits. Not covered: delegated runs' `run/start` fields, `run/end` outcomes other than `completed`, a failing `run/end`, `rechecks_modified_calls`, the `log` → `tracing` mapping. Paused clock where a limit is waited out.
- `tests/process_test.rs`: Node and Python plugins through a real loop with a scripted model; broken plugins as inline `node -e` scripts (exits, nonsense, hangs, non-UTF-8 on both streams, closes its input).
- `tests/conformance_test.rs`: both SDKs pass the suite with nothing skipped; a non-conforming plugin is reported.
- A missing `node` / `python3` skips (prints `SKIPPED`); `YOAGENT_PLUGINS_REQUIRE_RUNTIMES=1` (CI) makes it a failure.

A change to the protocol changes, together: `PROTOCOL.md`, `cases.json` and the conformance plugin's contract, both SDKs, both conformance plugins, `plugin.rs`, and `rules_test.rs`.

## Commands

```bash
cargo test --manifest-path integrations/yoagent-plugins/Cargo.toml
cargo clippy --manifest-path integrations/yoagent-plugins/Cargo.toml --all-targets
cargo clippy --manifest-path integrations/yoagent-plugins/Cargo.toml --all-targets --no-default-features
CLIPPY_CONF_DIR=$PWD/.github/clippy-wasm32 cargo clippy --manifest-path integrations/yoagent-plugins/Cargo.toml --target wasm32-unknown-unknown --no-default-features
```

CI job `plugins` runs these (plus fmt, docs and the conformance example for both SDKs) when a PR touches this folder or the core.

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

- `PROTOCOL.md`: the protocol, version 1. Carrier-neutral except its "Carriers" section. "Host functions" is a draft no code implements yet. Within a version only additions; both sides ignore unknown members.
- `src/carrier.rs`: `Carrier` (`request` — the caller gives up by **dropping the future**, which is the carrier's cue to send `cancel`; `notify`; `carries_notifications`; `attach(Arc<dyn FromPlugin>)`; `closed`), `CarrierError::{Closed, Plugin}`.
- `src/plugin.rs`: `Plugin` (the `Extension`), `PluginInfo::parse` (the `initialize` answer; `tools_only` empties hooks and both flags), the private `ask` (biased `select!`: cancel, then the reply, then the limit; a result that is not an object is `CallError::Invalid`), `PluginRun` (`RunHooks`; a failure the return type cannot carry goes through `failed` → `take_failure`, not recorded once the run is cancelled), `PluginTool`. Content from a plugin is text and image blocks only (`content_from`). `after_tool` reads the whole answer before it edits the output. Timers are `yoagent::rt::sleep` (the file builds for wasm32).
- `src/process.rs` (`process` feature, not wasm32): `ProcessCarrier`. One writer task owns stdin (dropping the carrier closes it), one reader task holds a `Weak`; `pending` and `closed` are taken in that lock order; the `GiveUp` drop guard sends `cancel {id}` only for a request still pending. `kill_on_drop` only: process groups, exit reasons and stderr tails are the hardening goal.
- `src/conformance.rs` (`process` feature): the runner for `conformance/cases.json` (subset matching, `$any`, `$absent`; each case a fresh process). `examples/conformance.rs` is its command line.
- `conformance/`: `cases.json`, the contract of the conformance plugin (`README.md`), and that plugin in Node and Python.
- `sdk/node/yoagent-plugin.mjs`, `sdk/python/yoagent_plugin.py`: single-file SDKs. Python answers each request on its own thread.

## Tests

- `tests/rules_test.rs`: the host's rules against a scripted in-memory `Carrier` (no process, no feature): every hook × every way of failing × required/advisory, what each request carries, tools-only, events by type, time limits. Paused clock where a limit is waited out.
- `tests/process_test.rs`: Node and Python plugins through a real loop with a scripted model; broken plugins as inline `node -e` scripts.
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

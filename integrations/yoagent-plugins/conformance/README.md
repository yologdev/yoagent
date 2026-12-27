# Conformance suite

This folder checks that a plugin SDK speaks the protocol in
[`PROTOCOL.md`](../PROTOCOL.md) over the child-process carrier.

- `cases.json`: messages to send to a plugin and the replies to expect.
- `plugins/`: the conformance plugin written with this repository's Node
  and Python SDKs, and once more in Go (`plugins/go`) against the
  specification alone, with no SDK.

To check an SDK, write the **conformance plugin** below with it and run the
suite against it:

```bash
cargo run --example conformance -- node conformance/plugins/conformance.mjs
cargo run --example conformance -- python3 conformance/plugins/conformance.py
(cd conformance/plugins/go && go build -o /tmp/conformance-go .) && cargo run --example conformance -- /tmp/conformance-go
```

A plugin that handles one request at a time adds `--lacks concurrent`,
which skips the cases that need overlapping requests; an SDK without host
calls adds `--lacks host_functions`.

## The conformance plugin

With `tools_only: true` it starts as usual. It answers `initialize` with:

- `protocol`: 1 for any host version from 1 up; an error for an older host.
- `name`: `conformance`.
- `hooks`: all seven (`run`, `input`, `before_model`, `before_tool`,
  `after_tool`, `stop`, `event`).
- `filters_tool_output`: `true`.
- `tools`: `echo`, `fail`, `refuse`, `wait`, `ask_host`, `seen`, each with a
  description and a `parameters` schema.

Hooks:

| Hook | What it answers |
|---|---|
| `input` | `reject` with reason `rejected` when `text` contains `reject`; else `pass`. |
| `before_model` | `note` with text `model:` followed by `model`. |
| `before_tool` | Reads `call.arguments`: `throw: true` fails the hook (throw, raise); `deny: true` answers `deny` with reason `denied`; `rewrite: true` answers `modify` with arguments `{"rewritten": true}`; anything else `allow`. |
| `after_tool` | When a text block of `output.content` contains `secret`: the whole content, with `secret` replaced by `[redacted]` in text blocks and every other block unchanged. Otherwise `{}`. |
| `stop` | `continue` with text `finish` when `answer` contains `unfinished` and `continues` is 0; else `accept`. |
| `run/start` | `{}`; for a run whose `label` is `tools`, `{tools}` with one tool `per_run`, which answers the text `per run`; for a run whose `label` is `none`, `{tools: []}`. A run given its own tools has only those: a call to another one is answered `-32602`. |
| `run/end` | `{}`, whatever the outcome. |
| `event` | Counts it. |

Tools:

| Tool | What it does |
|---|---|
| `echo` | Answers its `text` argument as one text block. |
| `fail` | Fails (throw, raise): the reply is an error. |
| `refuse` | Answers the text `refused` with `is_error: true`. |
| `wait` | Does not answer until the host cancels the request. Counts the cancel. |
| `ask_host` | Calls the host function `echo` with its `text` argument, as a call that belongs to this request (`during`, `run_id`). Answers the `text` of the result as one text block; when the host answers an error, the text `<code>: <message>` with `is_error: true`. |
| `seen` | Answers with `details`: `{events, runs_started, runs_ended, cancelled}`, the counts so far. With the argument `wait_for_cancelled: n` or `wait_for_events: n`, it first waits until that count is at least `n`. |

## The case file

`initialize` is the params of the `initialize` request the runner sends
before each case's steps; a case with `"initialize": false` sends its own.
Every case runs against a fresh plugin process. A case's `requires` lists
what the plugin must be able to do (`concurrent`, `host_functions`).

A step is one of:

| Step | Meaning |
|---|---|
| `send` | Write this message as one line. The runner adds `"jsonrpc": "2.0"`. |
| `send_line` | Write this text as one line, as it is. |
| `expect` | The plugin sends the reply with this `id` (or, without `id`, the notification with this `method`), and it matches. Other messages may come first. |
| `expect_request` | The plugin sends a request of its own with this `method` (a host call), and it matches. A later `send` whose `id` is `"$request"` answers it. |
| `close` | Close the plugin's input; it exits. |

Matching is by subset: every member named in the case must be in the
plugin's message with a matching value, and the message may have more. A
list in the case names items the plugin's list must contain. `{"$any":
"string"}` (or `number`, `boolean`, `object`, `array`) accepts any value of
that type; `{"$absent": true}` requires the member to be missing or `null`;
`{"$exactly": [...]}` is a list of exactly those items, in order.

When a case ends, the runner closes the plugin's input and reads its
output to the end; everything the plugin sent must have been expected. A
reply nothing asked for (to a notification, a second one, with `id: null`)
fails the case. Its `log` notifications are allowed, and so is an answer to
a request the case cancelled.

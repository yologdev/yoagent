# yoagent plugin protocol, version 1 (spike)

A plugin is a program the host starts. The host writes requests to its
stdin and reads replies from its stdout: JSON-RPC 2.0, one object per line.
stderr is the plugin's own (the host logs it at debug). The host asks, the
plugin answers: a plugin is never told something it must act on without
being asked, except the two notifications below.

Every request but `initialize` carries `run_id`. Several runs may be live
at once (sub-agents); requests of one run may overlap (parallel tool calls).

## Requests (host → plugin)

| Method | Params | Result |
|---|---|---|
| `initialize` | `protocol`, `host {name, version}` | `protocol`, `name`, `hooks` (list of the hook methods below it implements), `tools?`, `filters_tool_output?`, `rechecks_modified_calls?`, `messages?` (send the conversation with `before_model` and `stop`) |
| `run/start` | `label`, `depth`, `parent_run_id`, `delegated_by`, `inherited` | `{}`, or `{tools}` when the tools depend on the run |
| `run/end` | `outcome` (`completed` `stopped` `rejected` `cancelled` `failed`), `reason?` | `{}` |
| `tool/call` | `call {id, name, arguments}` | `content` (blocks), `details?`, `is_error?` |
| `input` | `text` | `{decision: "pass"}` or `{decision: "reject", reason}` |
| `before_model` | `model`, `system_prompt`, `tools` (names), `user_request`, `messages?` | `decision`: `continue`, `note` (`text`), `stop` (`reason`), `fail` (`reason`) |
| `before_tool` | `call`, `user_request`, `latest_user_text` | `decision`: `allow`, `modify` (`arguments`), `deny` (`reason`) |
| `after_tool` | `call`, `output {content, is_error}` | `{}` to keep it, or `{content}` to replace it |
| `stop` | `answer` (text), `stop_reason`, `continues`, `messages?` | `decision`: `accept`, `continue` (`text`), `fail` (`reason`) |

A tool is `{name, description, parameters}` (JSON Schema). A content block
is `{type: "text", text}` or `{type: "image", data, mimeType}`.

An error reply (`{id, error: {code, message}}`) is a failure of that hook.

## Notifications

- host → plugin `cancel {id}`: the host no longer waits for request `id`
  (its timeout passed, or the run was cancelled). Stop the work; no reply
  is read.
- host → plugin `event {run_id, event}`: an agent event, only when the
  plugin listed `event` in `hooks`. Nothing waits on it.
- plugin → host `log {level, message}`.

## What a failure means

The loop's rules for extensions, unchanged. A hook that errors, times out
(30 s by default; tools 300 s) or answers something else:

- `before_tool`: the call is denied, whatever the plugin's mode.
- `input`: the input is rejected.
- `after_tool`, `before_model`: the hook fails.
- A required plugin's failure fails the run; an advisory one's is logged.

A plugin whose process ends fails every request in flight and every later one.

## Not in version 1

Requests from the plugin to the host (dialogs, approvals, model calls);
tools that change in the middle of a run; progress and partial tool output.

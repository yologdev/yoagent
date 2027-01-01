# yoagent plugin protocol, version 1

A plugin is something a yoagent host asks questions. At fixed points of an
agent run the host sends a request and waits for one reply: may this tool
call run, is this input acceptable, run this tool. The host asks and the
plugin answers, so a plugin can do what a Rust `Extension` can and nothing
more.

This document defines the messages. How they travel is a **carrier**'s
business ([Carriers](#carriers)): a child process, a JavaScript
object, or an HTTP endpoint. Everything outside that section holds on every
carrier.

The words MUST, SHOULD and MAY are used as in RFC 2119.

## Messages

- A **request** has a `method` (a string) and `params` (a JSON object), and
  gets exactly one **reply**: a `result` (a JSON object) or an `error`.
- A **notification** has a `method` and `params` and gets no reply.
- Every request has an **id** that no other request from the same side
  shares while the connection lives. How it is written is the carrier's
  business; `cancel` names a request by it.

Rules that keep version 1 extensible:

- A receiver MUST ignore object members it does not know.
- A member documented as optional (`name?`) may be missing or `null`; both
  mean its default. A host may send either, so a plugin MUST accept both.
  An empty list is a value, not a default: `tools: []` offers no tools,
  `events: []` asks for no events.
- A request with a method the receiver does not know is answered with error
  `-32601`. A notification with an unknown method is ignored.
- The host sends a hook request only to a plugin that listed that hook in
  `initialize`.

## Lifecycle

1. The host sends `initialize`. Nothing else is sent before its reply.
2. For every agent run: `run/start`, then that run's hooks and tool calls,
   then `run/end`. The two run requests are sent only to a plugin that
   listed `run` among its hooks.
3. The carrier closes the plugin ([Carriers](#carriers)).

Every request and notification about a run carries its `run_id`. Several
runs may be live at once (sub-agents), and requests of one run may overlap
(the tool calls of one model response are judged and run concurrently). A
plugin MAY answer requests in any order. A plugin that handles one request
at a time is conformant; a cancel then reaches it late.

A run whose `run/start` failed, or was given up on, gets no `run/end`.

## Requests from the host

| Method | Sent when | Params | Result |
|---|---|---|---|
| `initialize` | Once, first | [below](#initialize) | [below](#initialize) |
| `run/start` | A run starts | `run_id`, `label?`, `depth`, `parent_run_id?`, `delegated_by?`, `inherited` | `{}`, or `{tools}` to replace the plugin's tools for this run |
| `run/end` | A run ended | `run_id`, `outcome`, `reason?` | `{}` |
| `tool/call` | The model calls one of the plugin's tools | `run_id`, `call` | `content`, `details?`, `is_error?` |
| `input` | A prompted run's input, before the model sees it | `run_id`, `text` | `{decision: "pass"}` or `{decision: "reject", reason}` |
| `before_model` | Before each model request | `run_id`, `model`, `system_prompt`, `tools`, `user_request?`, `messages?` | `decision`: `continue`; `note` with `text`; `stop` with `reason`; `fail` with `reason` |
| `before_tool` | Before any tool call runs, the agent's own tools included | `run_id`, `call`, `user_request?`, `latest_user_text?` | `decision`: `allow`; `modify` with `arguments`; `deny` with `reason` |
| `after_tool` | After a tool call ran | `run_id`, `call`, `output` | `{}` to keep the output, or any of `content`, `is_error`, `details` to replace that part |
| `stop` | The model ended its answer | `run_id`, `answer`, `stop_reason`, `continues`, `messages?` | `decision`: `accept`; `continue` with `text`; `fail` with `reason` |

### `initialize`

Params:

| Member | Type | Meaning |
|---|---|---|
| `protocol` | integer | The newest protocol version the host speaks. |
| `host` | `{name, version}` | Who is asking. Informational. |
| `host_functions` | list of strings, optional | The [host functions](#host-functions) this plugin may call. Missing: none. |
| `tools_only` | boolean, optional | `true`: the host will use this plugin's tools and send none of its hooks, whatever it declares: no `run/start` or `run/end` either, so its tools are the ones `initialize` lists. A plugin that exists to enforce a policy SHOULD answer with an error instead of running without effect. |

Result:

| Member | Type | Meaning |
|---|---|---|
| `protocol` | integer | The version the plugin will speak: the host's, or an older one. The host ends the connection when it does not speak it. |
| `name` | string, not empty | Names the plugin in logs and failure messages. |
| `version` | string, optional | The plugin's own version. Informational. |
| `hooks` | list of strings | The hooks it wants: any of `run`, `input`, `before_model`, `before_tool`, `after_tool`, `stop`, `event`; `[]` for none. Unknown names are ignored. Required: a host refuses a plugin whose `hooks` is missing or not a list of strings, since it would judge nothing without saying so. |
| `tools` | list of [tools](#tool), optional | The tools it offers to every run. |
| `filters_tool_output` | boolean, optional | Its `after_tool` removes something that must not get out. The host then withholds partial tool output, and withholds a result this hook could not filter. A host refuses a plugin that sets it without the `after_tool` hook. |
| `rechecks_modified_calls` | boolean, optional | Its `before_tool` is asked again when a later extension rewrote the arguments: a second request with the same `call.id` and the new arguments, not marked as a second look. A `deny` there wins; a `modify` there is ignored. A host refuses a plugin that sets it without the `before_tool` hook. |
| `messages` | boolean, optional | Send the conversation with `before_model` and `stop`. |
| `events` | list of strings, optional | With the `event` hook: the [event](#event) types to send. Missing: all. |

A plugin that cannot work with this host (it speaks only versions newer
than the host's, or refuses a mode) answers `initialize` with an error; the host reports its message and does
not use the plugin.

### Runs

`run/start`: `label` is the host's own name for the run (a session id,
say). `depth` is 0 for a top-level run and 1 for a sub-agent's run, and so
on. For a delegated run, `delegated_by` is the id of the tool call that
started it and `parent_run_id` the run that made that call. `inherited` is
`true` when the calling run has this plugin too.

`run/end`: `outcome` is one of `completed`, `stopped` (a limit or a hook
ended it), `rejected` (its input was refused), `cancelled`, `failed`.
`reason` says why when there is one. A plugin MUST accept an outcome it does
not know.

`run/end` is not guaranteed: a host that crashes or drops the run sends
none. Correctness must not depend on it. A host may bound it more tightly
than other requests, since the run is already over.

### Values

#### Tool

`{name, description?, parameters?, source?}`. `parameters` is a JSON Schema
object; missing means no parameters. Names are not empty and no two tools
of one list share one; a host refuses a list that breaks this. `source` names what inside the plugin
offers the tool (a package, a file) when one plugin hosts several; the host
reports it and gives it no meaning.

A tool named like one of the agent's own tools, or like an earlier
extension's, is not offered; the host logs it.

#### Call

`{id, name, arguments}`: the model's id for the call, the tool's name, and
its arguments as a JSON value.

#### Content

A list of blocks. A block is `{type: "text", text}` or
`{type: "image", data, mimeType}` (`data` is base64). A plugin MUST keep a
block of a type it does not know unchanged when it passes content on (an
`after_tool` that edits text). A host treats content from a plugin with a
block it does not know as a failed request.

#### Tool result

`tool/call`: `run_id` is left out when the host offers the tool outside the
plugin's runs (a plugin taken into use for its tools while a session is
already running); the tool is then one of those `initialize` listed.

`tool/call` answers `{content, details?, is_error?}`. `details` is any JSON
value for the host's user interface; the model does not see it. With
`is_error: true` the content's text is the error the model reads; a host
may drop its other blocks and `details`.

`modify`'s `arguments` is the call's new arguments, and required: a
`modify` without them is a failed request.

`after_tool`'s `output` is `{content, is_error, details?}`. A filter that
removes something from `content` should look at `details` too: the host's
user interface shows it.

#### User request

What the user asked, as far as the host can tell: `{text, latest, reply?,
source, run_prompts}`. `latest` is the latest message the user wrote.
`reply` is `{question, earlier_request?}` when `latest` is a short answer to
a question the assistant asked. `source` is `conversation` or `run_prompts`
(the conversation no longer showed the request, so it comes from the run's
prompts, listed in `run_prompts`). `text` is the same as one readable
string; its wording may change between host versions, so a policy SHOULD
read the parts. Missing when the host found no request.

`latest_user_text` is the text of the latest user message alone.

#### Messages and events

`messages` (when the plugin asked for them) is the conversation in the
host's own JSON form: for yoagent, its message serialization, which is
also what it stores in sessions (at `stop` the list may hold the host's
custom messages too, which the model never sees). `stop_reason` is the answer's stop reason
in the same form (`stop`, `length`, ...). `answer` is the answer's text.
`continues` counts how often this run was already told to continue at
`stop`.

`before_model`'s `tools` is the list of tool names offered this turn.

### `fail`

`before_model` and `stop` may answer `fail`. That is the plugin saying the
run must not go on, and it is subject to the plugin's mode like any other
failure ([Failure](#failure)): it fails the run when the host installed the
plugin as required, and is only logged when the plugin is advisory. A
plugin is not told its mode. One that must be able to end a run can still
do so in either mode with `before_model`'s `stop`, with `before_tool`'s
`deny`, or by rejecting the `input`.

## Errors

An error reply is `{code, message, data?}`. It always means the request
failed; what the host then does is under [Failure](#failure).

| Code | Meaning |
|---|---|
| `-32700` | The message was not valid JSON. |
| `-32600` | Not a request this protocol knows the shape of. |
| `-32601` | Unknown method. |
| `-32602` | Params the method cannot work with, such as a `tool/call` for a tool the plugin does not have. |
| `-32603` | The receiver failed internally. |
| `-32000` | The hook or tool itself failed. `message` says why. |
| `-32800` | The request was cancelled. |

Other codes are treated as `-32000`.

## Notifications

| Method | Direction | Params | Meaning |
|---|---|---|---|
| `cancel` | host to plugin | `id` | The host no longer waits for request `id`: its time ran out, or the run was cancelled. The plugin SHOULD stop that work. It MAY still reply; the host ignores it. |
| `event` | host to plugin | `run_id`, `event` | An agent event, for a plugin with the `event` hook. Events of one run arrive in order. Nothing waits on one, and no order is promised between events and requests: a run's last events may arrive after its `run/end`. |
| `log` | plugin to host | `level`, `message`, `run_id?`, `source?` | A log line. `level` is `error`, `warn`, `info` or `debug`; anything else reads as `info`. |

### Event

`event` is an agent event in the host's JSON form; its `type` member names
it (for yoagent: `agentStart`, `turnStart`, `messageEnd`,
`toolExecutionEnd`, `agentEnd`, ...). The `events` list in `initialize`
filters by that name. Events MUST NOT be used to enforce anything: they
arrive after the fact and may be dropped by a carrier under load.

## Failure

These are the host's rules for extensions, applied to a plugin. A request
**fails** when its reply is an error, when no reply came in the time the
host allows, when the reply is not what the method's result may be, or when
the plugin is gone.

| Request | When it fails |
|---|---|
| `before_tool` | The call is denied, whatever the plugin's mode. A policy that cannot answer does not allow. |
| `input` | The input is rejected. |
| `after_tool` | The output is withheld from the model. |
| `tool/call` | The call's result is an error the model reads. |
| `before_model`, `stop`, `run/start` | The hook fails. |
| `run/end`, `initialize` | Nothing is retried. A failed `initialize` means the plugin is not used. |

The host installs each plugin as **required** or **advisory**. Beyond the
table: a required plugin's failure fails the run; an advisory plugin's is
logged and the run goes on. A cancelled run is not a plugin's failure.

A plugin whose `run/start` failed is asked nothing more in that run, and
gets no `run/end` for it. Its `input`, `before_tool` and `after_tool` then
fail as the table says, so a policy that could not start a run denies in
it.

A decision that needs a `text` (`note`, `continue`) and has none, or an
empty one, is a failed request. A refusal (`reject`, `deny`, `stop`,
`fail`) stands without its `reason`.

How long the host waits is the host's setting, per hook. A hook a person
answers may be given no limit.

A plugin that is gone fails every request in flight and every later one.
The host does not restart it.

## Host functions

A plugin sometimes needs something from the host while it answers: ask the
person a question, get an approval, read the workspace path. The host
offers such things as named **host functions**. The names and their
arguments are the host's own (the protocol defines none). The host says
which ones this plugin may call in `initialize` (`host_functions`); a plugin
calls only those.

This is an addition to version 1: a host that has none sends no
`host_functions`, and a plugin that needs one checks that list.

### `host/call`

A request from the plugin to the host.

Params: `name`, `arguments` (a JSON object), and where the call comes from:
`during` (the `id` of the host's request the plugin is answering),
`run_id?`, `source?` (as in [Tool](#tool)).

Result: a JSON object, the function's own.

| Code | Meaning |
|---|---|
| `-32601` | This host takes no calls. |
| `-32602` | No function of that name for this plugin: unknown, or not granted. The two read the same. |
| `-32000` | The function failed. The message says why. |
| `-32800` | The request named in `during` ended first. |

- **Who called.** The host knows which plugin called from the connection
  the call came in on, and grants functions per connection. The plugin's
  `name`, and `source` (which part of it called), are the plugin's own
  words: good for a message, not for deciding what is allowed.
- **A call belongs to a request.** It names it in `during`, and ends when
  that request ends, however it ends (answered, given up, cancelled): the
  host then stops the function and answers the call `-32800`. A call
  without `during`, or naming a request that is already over, belongs to
  none: it ends when the plugin does. A host MAY bound how many calls a
  plugin has open and refuse one beyond that with `-32000`. A call made
  before `initialize` is answered is refused with `-32600`.
- **Time.** The time limit of the request keeps running while its host call
  waits. A host gives no limit to a hook whose host calls wait on a person.
- **Every call is answered** while the connection lives, so a plugin may
  wait for the reply without a limit of its own. When its input closes,
  open calls get no reply.
- **A tools-only plugin** may call the functions it was granted, like any
  other.

How a call travels is the carrier's:

- Where the plugin can send to the host at any time (a child process), it
  is a request in the other direction.
- Where the plugin is an object, the host hands `send` a second argument:
  an object with a `send(message)` of its own, which takes the request and
  resolves to its reply.
- Where the plugin only answers requests (HTTP), the call is a line of
  the `application/x-ndjson` response to the request it is answering, and
  its reply arrives as one more `POST` ([HTTP](#http)).

## Carriers

A carrier MUST deliver each request to the plugin and its one reply back,
MUST let the host give up on a request, and SHOULD tell the plugin so
(`cancel`). It MAY carry notifications; a host on a carrier without them
sends no events.

### Child process (stdio)

The host starts the plugin as a process and owns its standard streams.

- **Framing.** JSON-RPC 2.0, one message per line, UTF-8, `\n` (U+000A)
  between messages and none inside one. U+000A is the only line end: a
  reader MUST NOT split at U+2028 or U+2029, which JSON allows unescaped
  inside strings, nor at a lone U+000D, which may stand between tokens. Bytes that are not UTF-8 are read as
  U+FFFD, not as the end of the stream. The host writes to the plugin's standard
  input and reads its standard output. There is no size limit in the
  protocol; a host MAY refuse a line it finds too large and treat the
  plugin as gone.
- **Ids.** The host's request ids are integers, unique for the life of the
  process. The plugin's own request ids (its [host calls](#host-functions))
  are strings, so the two never look alike. A host answers a request it
  does not know with `-32601`.
- **Standard error** is the plugin's own. The host logs it.
- **Standard output is the protocol's.** A plugin MUST NOT print anything
  else there.
- **A line that is not a message** (not JSON, not an object, empty) is
  skipped by whoever reads it, host or plugin. It is not answered, and the
  messages after it are read as usual. A plugin answers `-32600` to an
  object that has an `id` and none of `method`, `result` and `error`. One
  with a `result` or an `error` is a reply, and is never answered.
- **Closing.** The host closes the plugin's standard input. The plugin MUST
  exit when it reads end of input; it need not answer requests still
  running. A host MAY kill the plugin instead of waiting for it to exit, so
  a plugin must not depend on cleaning up. A plugin whose standard output
  closes is gone.
- **Messages.** A request is `{"jsonrpc": "2.0", "id", "method", "params"}`,
  a reply `{"jsonrpc": "2.0", "id", "result"}` or
  `{"jsonrpc": "2.0", "id", "error"}`, a notification the request without
  `id`. A reply whose `id` the host is not waiting for is ignored.

### Object

Where host and plugin share a JavaScript runtime, or one can call the other
as an object (Cloudflare Workers: an object in the same Worker, a service
binding, a Durable Object stub, a Worker loaded at run time), the plugin is
an object with one function:

```
send(message, host?) -> reply, or a promise of it
```

- **Messages** are the ones above as plain objects, without `jsonrpc`:
  a request `{id, method, params}`, a notification `{method, params}`.
  Everything in them is JSON data, so a message survives being copied to
  another Worker.
- **A request** resolves to its reply: `{id, result}` or `{id, error}`,
  with the request's `id`. Anything else (another id, no object, a throw, a
  rejected promise) is a failed request. A throw is not a way to answer an
  error: across Workers only its message arrives.
- **A notification** (`cancel`, `event`) is sent the same way. What `send`
  returns for it is ignored, and so is a failure.
- **Ids.** The host's request ids are integers. One object may serve
  several hosts at once (a plugin kept in a module, a Durable Object
  called from many requests), and `cancel` names a request by its id
  alone, so a host draws its ids from one sequence for everything it
  sends and starts that sequence at a random number.
- **State.** A plugin keeps things between messages: a run's own tools,
  the requests a `cancel` may name. The object must therefore be the same
  one for every message of a connection. A Durable Object is; an entry
  point the runtime starts anew for each call is not, and suits only a
  plugin that needs neither (a policy that judges each request on its
  own). There a `cancel` reaches nothing, which is allowed: the host has
  stopped waiting either way.
- **Overlap.** The host calls `send` again while earlier calls are still
  waiting. `cancel` names a request whose `send` has not resolved; the
  plugin SHOULD then resolve it soon, with any reply.
- **From the plugin.** `host`, when the host passes it, is an object with
  a `send(message)` of its own: it takes a request of the plugin's (a
  [host call](#host-functions)) and resolves to its reply. A plugin sends
  no notifications: it logs with its runtime's own console. yoagent's
  object carrier does not end a host call with its request: the function
  runs to its end, and the plugin ignores a late reply.
- **Closing.** There is none: the host stops calling.

### HTTP

The plugin is a URL. Every message the host sends is a `POST` to it, whose
body is the message as one JSON object (with `"jsonrpc": "2.0"`, as on
stdio) and whose `Content-Type` is `application/json`.

- **A request** is answered `200` (a host takes any `2xx`) in one of two forms, told apart by the
  response's `Content-Type`:
  - `application/json`: the body is the reply, with the request's `id`.
  - `application/x-ndjson`: the body is a stream of messages, one JSON
    object per line (lines as on stdio), sent as they happen: the plugin's
    own requests ([host calls](#host-functions)) and notifications (`log`),
    then the reply, after which the body ends. A plugin answers this way
    when it calls the host while answering.

  Any other status, a body that ends without the reply, or a reply with
  another `id` is a failed request. The plugin may still be there.
- **A notification** (`cancel`, `event`) is a `POST` too. Any `2xx` takes
  it (`202` by custom); the body is ignored, and so is a failure. The host
  sends a connection's `event`s one after another, in order.
- **The reply to a plugin's request** is one more `POST`, whose body is the
  reply (`id` with `result` or `error`, no `method`). Any `2xx` takes it.
  A plugin's request ids are strings, unique among the calls it has open.
- **Giving up.** The host sends `cancel` and closes the request's
  connection. A plugin may notice either.
- **Sessions.** A plugin keeps things between messages: a run's own tools,
  the requests a `cancel` may name, its open host calls. A server that
  must find them again answers `initialize` with the header
  `Yoagent-Plugin-Session: <id>` (visible ASCII, at most 256 characters).
  The host then sends that header with every later message of the
  connection. A plugin that no longer knows a session answers `404`, and
  the host treats the plugin as gone. When it is done, the host sends
  `DELETE` with the header; the answer is ignored. A server that sets no
  header gets none, and serves every host with what it has.
- **Ids.** As for an [object](#object): one URL may serve several hosts,
  so a host's request ids are integers from one sequence with a random
  start.
- **Credentials** are the host's configuration, sent as headers it was
  given. They are not part of a message. A host SHOULD follow a redirect
  only within the URL's origin, so they do not travel to another host.
- **Limits.** The time limits are the host's, per hook, as on every
  carrier. A host MAY refuse a reply or a line larger than it is willing
  to hold.

## Versions

`protocol` is a single integer. Within a version, changes are additions
only: new optional members, new hooks (sent only when declared), new event
types, new error codes. A plugin written for version 1 keeps working with
every host that speaks version 1.

A change that an existing plugin or host would misread makes a new version.
A host that speaks several sends its newest in `initialize`; the plugin
answers with the one it will use.

## Not in version 1

- Progress and partial output from a plugin's tool while it runs.
- A plugin's tools changing in the middle of a run. A host that loads a
  plugin mid-session starts it and offers its tools from the next turn; the
  protocol needs nothing for that.
- Restarting a plugin that exited.

## Checking an implementation

`conformance/` holds the suite for plugin SDKs. An SDK passes it by running
the **conformance plugin** (`conformance/README.md` says what it must do)
through `conformance/cases.json`: a list of messages to send and replies to
expect, which needs no yoagent to run.

The host side is checked by this crate's tests (`tests/rules_test.rs`): a
scripted plugin that fails each request of the [Failure](#failure) table
in each way, except `run/end`.

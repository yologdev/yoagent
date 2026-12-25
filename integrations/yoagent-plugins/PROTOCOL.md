# yoagent plugin protocol, version 1

A plugin is something a yoagent host asks questions. At fixed points of an
agent run the host sends a request and waits for one reply: may this tool
call run, is this input acceptable, run this tool. The host asks and the
plugin answers, so a plugin can do what a Rust `Extension` can and nothing
more.

This document defines the messages. How they travel is a **carrier**'s
business ([Carriers](#carriers)): today a child process, later a JavaScript
object and an HTTP endpoint. Everything outside that section holds on every
carrier.

The words MUST, SHOULD and MAY are used as in RFC 2119.

## Messages

- A **request** has a `method` (a string) and `params` (a JSON object), and
  gets exactly one **reply**: a `result` (a JSON object) or an `error`.
- A **notification** has a `method` and `params` and gets no reply.

Rules that keep version 1 extensible:

- A receiver MUST ignore object members it does not know.
- A member documented as optional may be missing or `null`; both mean its
  default.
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
| `after_tool` | After a tool call ran | `run_id`, `call`, `output` | `{}` to keep the output, or `content` and/or `is_error` to replace them |
| `stop` | The model ended its answer | `run_id`, `answer`, `stop_reason`, `continues`, `messages?` | `decision`: `accept`; `continue` with `text`; `fail` with `reason` |

### `initialize`

Params:

| Member | Type | Meaning |
|---|---|---|
| `protocol` | integer | The newest protocol version the host speaks. |
| `host` | `{name, version}` | Who is asking. Informational. |
| `tools_only` | boolean, optional | `true`: the host will use this plugin's tools and send none of its hooks, whatever it declares. A plugin that exists to enforce a policy SHOULD answer with an error instead of running without effect. |
| `host_functions` | list of strings, optional | Names of the [host functions](#host-functions) this plugin may call. |

Result:

| Member | Type | Meaning |
|---|---|---|
| `protocol` | integer | The version the plugin will speak: the host's, or an older one. The host ends the connection when it does not speak it. |
| `name` | string, not empty | Names the plugin in logs and failure messages. |
| `version` | string, optional | The plugin's own version. Informational. |
| `hooks` | list of strings | The hooks it wants: any of `run`, `input`, `before_model`, `before_tool`, `after_tool`, `stop`, `event`. Unknown names are ignored. |
| `tools` | list of [tools](#tool), optional | The tools it offers to every run. |
| `filters_tool_output` | boolean, optional | Its `after_tool` removes something that must not get out. The host then withholds partial tool output, and withholds a result this hook could not filter. |
| `rechecks_modified_calls` | boolean, optional | Its `before_tool` is asked again when a later extension rewrote the arguments. A `deny` on that second look wins; a `modify` there is ignored. |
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
none. Correctness must not depend on it.

### Values

#### Tool

`{name, description, parameters, source?}`. `parameters` is a JSON Schema
object; missing means no parameters. `source` names what inside the plugin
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

`tool/call` answers `{content, details?, is_error?}`. `details` is any JSON
value for the host's user interface; the model does not see it. With
`is_error: true` the content is the error the model reads.

`after_tool`'s `output` is `{content, is_error, details?}`.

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
host's own JSON form: for yoagent, its `Message` serialization, which is
also what it stores in sessions. `stop_reason` is the answer's stop reason
in the same form (`stop`, `length`, ...). `answer` is the answer's text.
`continues` counts how often this run was already told to continue at
`stop`.

`before_model`'s `tools` is the list of tool names offered this turn.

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
| `event` | host to plugin | `run_id`, `event` | An agent event, in order, for a plugin with the `event` hook. Nothing waits on it. |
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

How long the host waits is the host's setting, per hook. A hook a person
answers may be given no limit.

A plugin that is gone fails every request in flight and every later one.
The host does not restart it.

## Host functions

> **Draft.** This section is part of version 1 so that carriers are designed
> for it, but no released host implements it yet, and its details may change
> until one does. A host that offers no host functions is conformant.

A plugin sometimes needs something from the host while it answers: ask the
person a question, get an approval, read the workspace path. The host
offers such things as named **host functions**. The names and their
arguments are the host's own (the protocol defines none); the host lists
the ones this plugin may call in `initialize`'s `host_functions`.

A call is: `name`, `arguments` (a JSON object), and where it comes from:
`during` (the id of the host request the plugin is answering), `run_id?`,
`source?` (as in [Tool](#tool)). Its outcome is a JSON object or an error.
The host knows which plugin called, and with `source`, which part of it.

One definition, delivered by each carrier in its own way:

- Where the plugin can send to the host at any time (a child process), a
  call is a request in the other direction: method `host/call`.
- Where the plugin is an object, the host passes it an object with a `call`
  function.
- Where the plugin only answers requests (HTTP), it answers the hook with
  "I need these calls first", and the host sends the hook again with their
  outcomes.

So a plugin that must work on every carrier makes host calls only while
answering a request, and names that request in `during`. A call outside any
request is possible only where the carrier has a way back.

A call to a function the host did not list is answered `-32601`.

## Carriers

A carrier MUST deliver each request to the plugin and its one reply back,
MUST let the host give up on a request, and SHOULD tell the plugin so
(`cancel`). It MAY carry notifications and host functions; a host on a
carrier without them does not offer the `event` hook or host functions.

### Child process (stdio)

The host starts the plugin as a process and owns its standard streams.

- **Framing.** JSON-RPC 2.0, one message per line, UTF-8, `\n` between
  messages and none inside one. The host writes to the plugin's standard
  input and reads its standard output. There is no size limit in the
  protocol; a host MAY refuse a line it finds too large and treat the
  plugin as gone.
- **Ids.** The host's request ids are integers, unique for the life of the
  process. A plugin's own request ids (for `host/call`) are its own choice
  of integers or strings; the two directions do not share ids.
- **Standard error** is the plugin's own. The host logs it.
- **Standard output is the protocol's.** A plugin MUST NOT print anything
  else there.
- **A line that is not a message** (not JSON, not an object, empty) is
  skipped by whoever reads it, host or plugin. It is not answered, and the
  messages after it are read as usual.
- **Closing.** The host closes the plugin's standard input. The plugin MUST
  exit when it reads end of input. A host MAY kill a plugin that does not.
  A plugin whose standard output closes is gone.
- **Messages.** A request is `{"jsonrpc": "2.0", "id", "method", "params"}`,
  a reply `{"jsonrpc": "2.0", "id", "result"}` or
  `{"jsonrpc": "2.0", "id", "error"}`, a notification the request without
  `id`. A reply whose `id` the host is not waiting for is ignored.

### Object, and HTTP

Not specified yet. They will be added to this document with the code that
implements them, without changing anything above.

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
scripted plugin that fails in each way the [Failure](#failure) table names,
on every hook, as a required and as an advisory plugin.

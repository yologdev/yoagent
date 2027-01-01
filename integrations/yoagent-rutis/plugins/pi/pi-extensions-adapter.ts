// pi extensions in yoagent: the tools and tool policies of pi coding-agent
// extensions (https://github.com/earendil-works/pi), offered to yoagent
// agents through the yoagent-rutis bridge.
//
// pi extensions are TypeScript modules written against pi's `ExtensionAPI`.
// This adapter loads them with pi's own loader (so their imports — TypeBox,
// `defineTool`, pi's helpers — resolve to pi's real packages, installed
// here), then maps the part of the API that belongs to an agent loop onto
// one yoagent handler. Load it as a rutis-loader row of a Node runtime whose
// package.json is this directory's, with `yoagent` shared in the loader's
// catalog, and list the extensions in its config (files, or directories with
// an `index.ts` / `index.js`; relative paths resolve against `cwd`):
//
//   { "name": "<this file>", "config": { "extensions": ["./my-ext.ts"], "cwd": "/repo" } }
//
// What maps (following pi 1.1.0's own runner and agent loop):
//   pi.registerTool         a yoagent tool, offered while pi would activate it
//                           (exposure `direct` / `model-only`, `defaultActive`
//                           not false, active under `setActiveTools`; the
//                           first registration of a name wins). Arguments go
//                           through `prepareArguments` and pi's validation
//                           before any policy sees them; `execute` gets the
//                           arguments the policies left, and only those: a
//                           call another handler rewrote afterwards is not
//                           run. A throw or `isError` is an error result;
//                           text and image blocks pass through as they are
//                           (pi's shape is yoagent's).
//                           `ctx.executeTool` calls another pi tool the way pi
//                           does (prepared, validated, judged by `tool_call`
//                           with `parentToolCallId`, results through
//                           `tool_result`; never rejects); yoagent's own tools
//                           are not reachable from it. `ctx.tools` lists the
//                           callable ones. Config `nestedCalls` narrows both
//                           (`own-extension`, `off`).
//                           A tool that overrides one of pi's built-ins
//                           (`read`, `edit`, ...) makes the adapter deny
//                           yoagent's counterpart (`read_file`, ...), so the
//                           model cannot go around it. A tool named exactly
//                           like a yoagent built-in (pi's sandboxed `bash`)
//                           refuses the load unless the host says it left
//                           that built-in out (`withoutBuiltins`).
//   pi.setActiveTools       an allowlist over the tools pi knows (yoagent's
//                           built-ins under pi's names, the extensions'
//                           tools): those outside it are not offered and
//                           their calls are denied; tools pi does not know
//                           (MCP, sub-agents, the host's own) are not
//                           affected, as in pi. A tool registered later that
//                           pi would activate joins it, as pi's registry
//                           refresh does. `getActiveTools` / `getAllTools`
//                           answer from the same view.
//   on("tool_call")         `before_tool`, for every call of the run. yoagent's
//                           built-ins are judged under pi's names (TOOL_NAMES),
//                           their arguments translated both ways and a
//                           relative `path` resolved against `cwd` first, so
//                           the tool acts where the policy looked (built-ins
//                           only). `{ block }` denies (`terminate: true` also
//                           stops the run at its next model request — stricter
//                           than pi, which ends only a batch whose results all
//                           set it); in-place changes to
//                           `event.input` rewrite the arguments (a field the
//                           yoagent tool does not have denies the call); a
//                           handler that throws blocks, as in pi.
//   on("tool_result")       `after_tool`: changes to content, details and
//                           isError are chained; only the fields a handler
//                           set are applied (a replaced content keeps its text
//                           and image blocks). A handler that throws withholds the result
//                           — unlike pi, which skips it: a redaction that
//                           failed must not let the raw output through.
//   on("input")             `on_input`: `handled` rejects the prompt (it never
//                           reaches the agent, as in pi); `transform` and a
//                           handler that throws reject it too (yoagent cannot
//                           rewrite a prompt; failing closed).
//   on("before_agent_start") `before_model`: the handlers run once per run;
//                           text they add around `event.systemPrompt` is a
//                           note on the latest user turn of every request of
//                           the run (yoagent never rewrites the system prompt
//                           — the prompt cache depends on it). A handler that
//                           throws, replaces the prompt or changes
//                           `systemPromptOptions` is skipped with a warning
//                           (its policy does not apply); the others still
//                           count. A returned `message` is dropped, the same
//                           handler's addition kept.
//   on("session_start")     fired once, when the adapter starts; a handler
//                           that throws refuses the load (its extension did
//                           not finish setting up — its policies included).
//   on("session_shutdown")  when it unloads.
//   on("message_end")       checked, not applied: each message of the run is
//   on("context")           passed (a copy) to the `message_end` handlers
//                           once — the assistant message in `before_tool`,
//                           before any of its tools runs; prompts and tool
//                           results in `before_model`; the answer in
//                           `on_stop` — and the messages each request sends
//                           to the `context` handlers in `before_model`. A
//                           handler that only reads is fine; one that would
//                           change what it got (a returned `message` /
//                           `messages`, or an edit in place) stops the
//                           adapter, as a deciding event registered late
//                           does: yoagent cannot apply the change. A throw
//                           is reported and changes nothing, as in pi. Only
//                           when such handlers exist at load is the run's
//                           conversation asked for (`options.messages`):
//                           then one registered later is checked the same
//                           way; without any at load, one registered later
//                           is refused like any deciding event. A check the
//                           hook's timeout or the run's cancel cuts short
//                           does not pass (denied / stopped, run again next
//                           time). "Once" is per message as sent: one that
//                           compaction truncated or summarized is new. The
//                           answer's check comes after it was given: a
//                           rewrite fails the run only for a required bridge,
//                           and refuses every later run.
//
// Observers (OBSERVED_EVENTS: `agent_start` / `agent_end`, `turn_start` /
// `turn_end`, `message_start` / `message_update`, `tool_execution_*`) fire
// from yoagent's event stream when a handler for them exists at load (the
// bridge's `on_event`, subscribed to the yoagent types they need): after the
// fact and in order, on copies, on the adapter's own chain (`on_event` returns
// at once, so a slow observer never meets the bridge's per-event timeout; a
// handler gets OBSERVER_HANDLER_BUDGET_MS before the chain moves on; past
// MAX_OBSERVER_BACKLOG waiting, streaming events are dropped, lifecycle ones
// past twice that, counted and reported per burst; unloading waits up to
// OBSERVER_DRAIN_MS for the queue — and for the `agent_end` of every run that
// already finished, which the bridge delivers after `finish` — before
// `session_shutdown`), a result ignored
// (`turn_end`'s `continue` / `entries` reported once), a throw reported once per run; tool calls under pi's names and argument shapes, in the tool
// events and inside messages; `turn_end` only for a turn that ended with an
// assistant message (the index advances at every turn's end), with generated
// entry ids and an empty context preview. `message_end` (the checked path) is
// not ordered with these. One registered later fires if its types are subscribed.
//
// What does not map: no other event is ever fired. Events that would decide
// or rewrite something yoagent does (DECIDING_EVENTS: `context_with_system`,
// `before_provider_request`, ...; `context` and `message_end` too when
// registered after load) refuse the load unless listed in `allowUnmapped`; the rest (an
// observer registered after load whose types are not subscribed, pi's session
// events, `agent_before_settle`, `agent_settled`), commands, shortcuts, flags, renderers, model
// providers, virtual models and MCP servers are reported (at info: expected,
// not a fault; a load failure with `strict`). One registered after load (in a handler or a
// tool) is reported at the next model request or tool call, and a deciding
// one stops the adapter: that run, and every later call, refused. Warnings
// go to the host's logs (`yoagent.log`, else stderr). `pi.appendEntry` and
// `pi.sendMessage` are recorded in the adapter's in-memory session (readable
// through `ctx.sessionManager`; a displayed message is also logged; a message
// never starts a turn, unless the host grants the extension `wakeFor`); other
// runtime actions (`pi.sendUserMessage` without that grant, `pi.setModel`,
// ...) throw "not available in yoagent". `pi.exec` runs only what the host's
// `exec` / `execFor` setting allows (default nothing; `"gate"` asks the host's
// `host_approval` per call; a refusal is a failed command, code 126, empty
// stdout): each factory gets its own `pi`, with `exec` gated and, with
// `wakeFor`, `sendUserMessage` / `sendMessage` waking the host's session
// (`host_session.wake(text, file)`), so extensions are imported through pi's
// loader by a generated wrapper and run with its `loadExtensionFromFactory`
// (`loadGated`; every load, whatever the grants are). Host services reach the
// adapter re-provided by `host-approval.ts` / `host-session.ts`, the way
// `host-ui.ts` brings `ui`; `ask` and `wake` name the extension's file last (`judge` gets the
// argv and cwd only).
// Fixed answers — `ctx.isProjectTrusted()` (`projectTrustedFor`, else the
// host's `projectTrusted`, default false), `ctx.model`, `ctx.modelRegistry`,
// `ctx.getContextUsage()`, print-mode dialogs — are logged once per
// extension, question and answer as `[pi] fixed answer (<file>): …`. `ctx.hasUI` is false and `ctx.ui` behaves as in
// pi's print mode: `confirm` answers false, `select` and `input` nothing, so
// a policy that would ask the user denies instead. When the host provides a
// `ui` service (yobuild's frontend, experimental) and loads `host-ui.ts` next
// to this adapter, the context is pi's RPC mode instead: `hasUI` true, and
// `select`, `confirm`, `input`, `editor` and `notify` reach the user through
// it (no frontend or no answer: the same safe defaults).

import { randomUUID } from 'node:crypto'
import { isAbsolute, resolve } from 'node:path'
import { definePlugin } from '@arcships/rutis'
import type { Cancellable, ContentBlock, Message, RunInfo, Stop, ToolCall, ToolOutput, ToolResult, ToolSpec, Yoagent } from '../yoagent.d.ts'

export interface Config {
  /** The handler's name in the bridge (unique across the host's plugins). */
  name?: string
  /** pi extensions (files, or directories with an `index.ts` / `index.js`), loaded in order. */
  extensions: string[]
  /** The project directory extensions see as `ctx.cwd`; relative paths resolve against it (default: the runtime's). */
  cwd?: string
  /** yoagent tool name → the pi tool name policies see (merged over TOOL_NAMES). */
  toolNames?: Record<string, string>
  /** yoagent built-ins the host left out, so pi tools of the same name are the ones that run. */
  withoutBuiltins?: string[]
  /** Deciding events (DECIDING_EVENTS) the host accepts going unenforced. */
  allowUnmapped?: string[]
  /** Fail loading when an extension registers anything else that does not map. */
  strict?: boolean
  /**
   * Which tools a pi tool may call through `ctx.executeTool`. Nested calls are judged by pi's
   * `tool_call` handlers only, never by the host's per-call policies, so a host that trusts tools
   * per extension narrows them: `"any"` (default, as pi), `"own-extension"` (only tools whose winning
   * registration is the calling tool's own extension's), `"off"`. A refused call is an error result to the caller.
   */
  nestedCalls?: 'any' | 'own-extension' | 'off'
  /**
   * What `pi.exec(command, args)` may run: `false` or `[]` (default: nothing), `true` (anything,
   * as pi), or the commands allowed, each matched against `command` exactly: `"git"` allows `git`
   * (found on `PATH`), not `/usr/bin/git` or `./git`. Only the command is checked; its arguments
   * and `options.cwd` are the extension's, so allowing a command that can run others (`git`, `sh`,
   * `node`, `npx`) allows those too. A refused call resolves as a failed command (code 126, empty
   * `stdout`, the reason in `stderr`) and is reported at warn, once per extension, command and
   * kind of refusal (a cancel only at debug).
   * This gates pi's API only: an extension is code the host runs and may start processes itself.
   *
   * `"gate"` asks the host about each call: `host_approval.judge([command, ...args], cwd?)`
   * (`cwd` is `options.cwd` resolved against the adapter's, left out when the extension passed
   * none — the call then runs in the adapter's `cwd`) answering `{free: true}` runs it; otherwise
   * `host_approval.ask(question, details | null, file)` with the judge's `question` and `details`
   * and the extension's file, and only `"allow"` runs it. Any other answer, a host error, a cancel
   * or no `host_approval` service (load `host-approval.ts`) is a refusal, as above; so is an
   * `options.cwd` that is not a path string, unjudged. What runs is what was judged (copied when
   * the call is made). `judge` is bounded at 30 s; `ask` is the host's to time out.
   */
  exec?: Grant
  /**
   * Grants for single extensions, over `exec`: an extension file (as in `extensions`, resolved
   * against `cwd`) → its own `true` / `false` / command list / `"gate"`. A key naming no loaded
   * extension refuses the load (a typo would otherwise grant nothing, silently); so for the other
   * `…For` settings.
   */
  execFor?: Record<string, Grant>
  /** What `ctx.isProjectTrusted()` answers (default `false`; pi's own default is `true`). */
  projectTrusted?: boolean
  /** `projectTrusted` for single extensions, keyed like `execFor`: what a handler or tool of that file is told. */
  projectTrustedFor?: Record<string, boolean>
  /**
   * Extensions whose `pi.sendUserMessage(content)`, and `pi.sendMessage` with `triggerTurn` or
   * `deliverAs`, wake the host's session: `host_session.wake(text, file)` (the content as text;
   * load `host-session.ts`). Keyed like `execFor`; default none. pi's calls return nothing, so a
   * refusal (a host error, no answer in 30 s, or no service) cannot reach the extension: it is
   * reported at warn, once per extension and kind (repeats at debug). A wake while extensions
   * load, or once the adapter starts unloading, throws. Without the grant, `sendUserMessage`
   * throws "not available in yoagent" and `sendMessage` is recorded only.
   */
  wakeFor?: Record<string, boolean>
  /**
   * What `ctx.model` is: the model the agent runs. Default: the run's model id (from yoagent's
   * request), under provider `yoagent`; before the first request, `undefined`.
   */
  model?: ModelSpec
  /**
   * What `ctx.modelRegistry` lists (`getAll`, `getAvailable`, `find`; default: `model`, if
   * set). Read-only: its other methods — credentials, model calls, provider registration —
   * throw "not available in yoagent".
   */
  models?: ModelSpec[]
}

/** What `pi.exec` may run: nothing, anything, these commands, or what the host approves per call. */
export type Grant = boolean | string[] | 'gate'

/** The host's `host_approval` service (yobuild's), re-provided as `pi-host-approval` by `host-approval.ts`. */
interface HostApproval {
  judge(argv: string[], cwd?: string): Promise<{ free?: boolean; judged?: boolean; question?: string; details?: string } | undefined>
  ask(question: string, details: string | null, file: string): Promise<unknown>
}

/** The host's `host_session` service, re-provided as `pi-host-session` by `host-session.ts`. */
interface HostSession {
  wake(text: string, file: string): Promise<unknown>
}

/** How long the adapter waits for `host_approval.judge` and `host_session.wake` (asking the user is not bounded here). */
const HOST_CALL_MS = 30_000

/** `promise`, or a rejection naming `what` after `ms`. */
function bounded<T>(what: string, promise: Promise<T>, ms: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const late = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${what} took longer than ${ms / 1000} s`)), ms)
  })
  return Promise.race([promise, late]).finally(() => clearTimeout(timer))
}

/** A model as the host describes it to pi extensions. */
export interface ModelSpec {
  provider: string
  id: string
  name?: string
  contextWindow?: number
  maxTokens?: number
  reasoning?: boolean
  /** Input kinds (default `["text"]`). */
  input?: ('text' | 'image')[]
}

/** A host's model in pi's `Model` shape (frozen; `api` is `yoagent`, no costs or credentials). */
function piModel(spec: ModelSpec) {
  return Object.freeze({
    id: spec.id,
    name: spec.name ?? spec.id,
    api: 'yoagent',
    provider: spec.provider,
    baseUrl: '',
    input: Object.freeze([...(spec.input ?? ['text'])]),
    cost: Object.freeze({ input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }),
    reasoning: spec.reasoning ?? false,
    contextWindow: spec.contextWindow ?? 128_000,
    maxTokens: spec.maxTokens ?? 4_096,
  })
}

/** Whether `value` is a usable `ModelSpec`. */
const isModelSpec = (value: unknown): value is ModelSpec => {
  const m = value as ModelSpec
  return (
    !!m &&
    typeof m === 'object' &&
    typeof m.provider === 'string' &&
    !!m.provider &&
    typeof m.id === 'string' &&
    !!m.id &&
    (m.name === undefined || typeof m.name === 'string') &&
    (m.contextWindow === undefined || (Number.isInteger(m.contextWindow) && m.contextWindow > 0)) &&
    (m.maxTokens === undefined || (Number.isInteger(m.maxTokens) && m.maxTokens > 0)) &&
    (m.reasoning === undefined || typeof m.reasoning === 'boolean') &&
    (m.input === undefined || (Array.isArray(m.input) && m.input.every((i) => i === 'text' || i === 'image')))
  )
}

/**
 * A read-only `ModelRegistry` over the host's models: the lookups pi extensions use to see
 * models (all of them chat models; `refresh` does nothing); everything else (credentials, model
 * calls, registering providers) throws, reported once. It cannot be written to.
 */
function readOnlyRegistry(models: ReturnType<typeof piModel>[]) {
  const find = (provider: string, id: string) => models.find((m) => m.provider === provider && m.id === id)
  const ofType = (type: string, provider?: string) =>
    type === 'chat' ? models.filter((m) => provider === undefined || m.provider === provider) : []
  const reads: Record<string, (...args: never[]) => unknown> = {
    getAll: () => [...models],
    getAvailable: () => [...models],
    find,
    findOfType: (type: string, provider: string, id: string) => (type === 'chat' ? find(provider, id) : undefined),
    getModelOfType: (type: string, provider: string, id: string) => (type === 'chat' ? find(provider, id) : undefined),
    getModelsOfType: ofType,
    getAvailableOfType: async (type: string, provider?: string) => ofType(type, provider),
    refresh: async () => ({ aborted: false, errors: new Map() }),
    getError: () => undefined,
    getProviderDisplayName: (provider: string) => provider,
    hasConfiguredAuth: () => false,
    isUsingOAuth: () => false,
    getRegisteredProviderIds: () => [...new Set(models.map((m) => m.provider))],
  }
  const refused = new Set<string>()
  return new Proxy(reads, {
    set: () => false,
    defineProperty: () => false,
    setPrototypeOf: () => false,
    deleteProperty: () => false,
    get: (target, key) => {
      // Not a promise, and `JSON.stringify` sees an object with no own data.
      if (typeof key !== 'string' || key === 'then' || key === 'toJSON') return undefined
      if (key in target) return target[key]
      return () => {
        const why = `ctx.modelRegistry.${key}() is not available in yoagent (no credentials, model calls or providers are handed to extensions)`
        if (!refused.has(key)) {
          refused.add(key)
          report('info', `[pi] ${why}`)
        }
        throw new Error(why)
      }
    },
  })
}

/**
 * yoagent's built-in tools under the names pi's own built-ins have, so a pi
 * policy written for `write` or `bash` judges yoagent's `write_file` and
 * `bash`. Arguments are translated both ways (ARGS).
 */
const TOOL_NAMES: Record<string, string> = {
  bash: 'bash',
  read_file: 'read',
  write_file: 'write',
  edit_file: 'edit',
  search: 'grep',
  list_files: 'find',
}

/** The arguments yoagent's built-ins take: a rewrite to any other field cannot apply. */
const YOAGENT_KEYS = new Map(
  Object.entries({
    bash: ['command'],
    read_file: ['path', 'offset', 'limit'],
    write_file: ['path', 'content'],
    edit_file: ['path', 'old_text', 'new_text'],
    search: ['pattern', 'path', 'include', 'case_sensitive'],
    list_files: ['path', 'pattern', 'max_depth'],
  }).map(([tool, keys]) => [tool, new Set(keys)]),
)

type Args = Record<string, unknown>

/**
 * yoagent ↔ pi argument shapes, where they differ, keyed by the yoagent
 * built-in: only those calls are translated (a pi tool that is itself named
 * `edit` keeps its arguments as they are).
 */
const ARGS = new Map<string, { toPi(args: Args): Args; fromPi(input: Args): Args }>(
  Object.entries({
    edit_file: {
      toPi: ({ old_text, new_text, ...rest }: Args) => ({ ...rest, edits: [{ oldText: old_text, newText: new_text }] }),
      fromPi: ({ edits, ...rest }: Args) => {
        const list = edits as { oldText?: unknown; newText?: unknown }[] | undefined
        if (!Array.isArray(list) || list.length !== 1) {
          throw new Error("a pi extension rewrote `edits` into something other than one edit, which yoagent's edit_file cannot run")
        }
        return { ...rest, old_text: list[0].oldText, new_text: list[0].newText }
      },
    },
    search: {
      toPi: ({ include, case_sensitive, ...rest }: Args) => ({
        ...rest,
        ...(include === undefined ? {} : { glob: include }),
        // yoagent's search is case-insensitive unless asked; pi's grep is case-sensitive unless asked.
        ignoreCase: !(case_sensitive ?? false),
      }),
      fromPi: ({ glob, ignoreCase, ...rest }: Args) => ({
        ...rest,
        ...(glob === undefined ? {} : { include: glob }),
        case_sensitive: ignoreCase === false,
      }),
    },
    list_files: {
      // pi's `find` requires a pattern; yoagent's list_files has an optional one.
      toPi: ({ pattern, ...rest }: Args) => ({ ...rest, pattern: pattern ?? '*' }),
      fromPi: ({ pattern, ...rest }: Args) => (pattern === '*' ? rest : { ...rest, pattern }),
    },
  }),
)

/** What `before_agent_start` handlers see as `event.systemPrompt`. */
const PROMPT_MARK = '\u0000yoagent-system-prompt\u0000'

/** The events this adapter fires. */
const MAPPED_EVENTS = new Set(['tool_call', 'tool_result', 'input', 'before_agent_start', 'session_start', 'session_shutdown'])

/**
 * Unfired events whose handlers would decide or rewrite something yoagent does: they refuse the
 * load. `context` and `message_end` are checked at run time instead when present at load (CHECKED_EVENTS).
 */
const DECIDING_EVENTS = new Set([
  'context',
  'context_with_system',
  'message_end',
  'before_provider_request',
  'before_provider_headers',
])

/** Events whose handlers run on copies, stopping the adapter if one would change what it got. */
const CHECKED_EVENTS = new Set(['context', 'message_end'])

/**
 * pi's observer events, fired from yoagent's event stream (`on_event`):
 * after the fact, so a handler's result changes nothing. Each needs the
 * yoagent event types listed. `message_end` is not here: its handlers run
 * on the checked path (CHECKED_EVENTS), once per message.
 */
const OBSERVED_EVENTS = new Map<string, string[]>([
  ['agent_start', ['agentStart']],
  ['agent_end', ['agentEnd']],
  // Both need both: the turn index advances at every turn's end, as in pi.
  ['turn_start', ['turnStart', 'turnEnd']],
  ['turn_end', ['turnStart', 'turnEnd']],
  ['message_start', ['messageStart']],
  ['message_update', ['messageUpdate']],
  ['tool_execution_start', ['toolExecutionStart']],
  ['tool_execution_update', ['toolExecutionStart', 'toolExecutionUpdate']],
  ['tool_execution_end', ['toolExecutionEnd']],
])

/**
 * Most observer events waiting for slow handlers: past it, streaming events
 * (`message_update`, `tool_execution_update`) are dropped; lifecycle events
 * (starts and ends) only past twice as many, so a tracer's spans close.
 */
const MAX_OBSERVER_BACKLOG = 1000

/** Events whose loss leaves only a gap in a stream, not an open span. */
const STREAMING_EVENTS = new Set(['message_update', 'tool_execution_update'])

/**
 * How long one observer handler may take before the queue moves on without
 * it (it is reported once per run; the handler itself is not stopped).
 */
const OBSERVER_HANDLER_BUDGET_MS = 30_000

/**
 * How long unloading waits, before `session_shutdown`, for the `agent_end` of runs that just
 * finished and then for queued observer events. Also how long a finished run waits for its
 * `agentEnd` before it is presumed lost (`forgetStranded`).
 */
const OBSERVER_DRAIN_MS = 5_000

/** pi's names for yoagent's stream deltas (`message_update`'s `assistantMessageEvent.type`). */
const DELTA_TYPES: Record<string, string> = { text: 'text_delta', thinking: 'thinking_delta', toolCallDelta: 'toolcall_delta' }

/** pi's message shape from yoagent's (they match; pi's assistant messages also name their API). */
const piMessage = (message: Message) =>
  structuredClone(message.role === 'assistant' && message.api === undefined ? { ...message, api: 'yoagent' } : message)

/** pi runtime actions with no yoagent counterpart. */
const UNSUPPORTED_ACTIONS = [
  'sendUserMessage',
  'setSessionName',
  'getSessionName',
  'setLabel',
  'getSettings',
  'getCommands',
  'getThinkingLevel',
  'setThinkingLevel',
]

/** Any theme call returns its text unstyled (`theme.fg('dim', text)` → text). */
const PLAIN_THEME = new Proxy({} as Record<string, unknown>, {
  get: (_target, key) =>
    key === 'then' ? undefined : key === 'name' ? 'plain' : (...args: unknown[]) => args[args.length - 1],
})

/** Where diagnostics go: the host's logs through `yoagent.log` once `apply` has the service, else stderr. */
let report = (level: 'error' | 'warn' | 'info' | 'debug', message: string) => {
  console.warn(message)
}

/**
 * A question pi's API asks that this adapter answers with a fixed value: said
 * once per extension, question and answer (per runtime, shared by every adapter in it), at info, under one tag hosts can search for, so a plugin
 * that does nothing can be traced to the answer it got. `file` is the asking extension's, when one asked.
 */
const answered = new Set<string>()
function fixedAnswer<T>(question: string, answer: T, shown: string = JSON.stringify(answer) ?? 'undefined', file?: string): T {
  // Keyed by the answer too: two adapters in one runtime may answer differently.
  const key = `${file ?? ''}\0${question}\0${shown}`
  if (!answered.has(key)) {
    answered.add(key)
    report('info', `[pi] fixed answer${file ? ` (${file})` : ''}: ${question} → ${shown}`)
  }
  return answer
}

/** pi's print-mode UI (its `noOpUIContext`): nothing to show, no one to ask. `file`: the extension asking. */
const noUi = (file?: string) => new Proxy(
  {
    select: async () => fixedAnswer('ctx.ui.select() (no user to ask)', undefined, undefined, file),
    confirm: async () => fixedAnswer('ctx.ui.confirm() (no user to ask)', false, undefined, file),
    input: async () => fixedAnswer('ctx.ui.input() (no user to ask)', undefined, undefined, file),
    editor: async () => fixedAnswer('ctx.ui.editor() (no user to ask)', undefined, undefined, file),
    custom: async () => fixedAnswer('ctx.ui.custom() (no user to ask)', undefined, undefined, file),
    notify: (message: string, level?: string) =>
      report(level === 'error' ? 'error' : level === 'warning' ? 'warn' : 'info', `[pi ${level ?? 'info'}] ${message}`),
    onTerminalInput: () => () => {},
    getEditorText: () => '',
    getAllThemes: () => [],
    getTheme: () => undefined,
    getToolsExpanded: () => false,
    setTheme: () => ({ success: false, error: 'UI not available' }),
    theme: PLAIN_THEME,
  } as Record<string, unknown>,
  {
    // Every other UI call (setStatus, setWidget, ...) does nothing, as in pi;
    // `then` stays undefined so the object is not mistaken for a promise.
    get: (target, key) => (key in target ? target[key as string] : key === 'then' ? undefined : () => undefined),
  },
)
const NO_UI = noUi()

/** The host's `ui` service (yobuild's frontend), when it provides one. */
interface HostUi {
  request(request: Record<string, unknown>, timeoutMs?: number): Promise<unknown>
  withdraw?(key: string): Promise<void>
}

/**
 * pi's RPC-mode UI over the host's `ui` service: dialogs reach whichever
 * frontend answers first; a failure, no frontend or no answer in time gives
 * print mode's answer.
 */
const hostUi = (ui: HostUi, contextSignal?: AbortSignal, file?: string) => {
  const ask = async (request: Record<string, unknown>, opts?: { timeout?: number; signal?: AbortSignal }) => {
    // When the hook is cancelled (the run stopped, the policy timed out) the
    // question is withdrawn: frontends close its dialog. rutis's JavaScript runtime (as of 0.9) cannot
    // cancel a plugin's call to the host, so the adapter says so by key.
    const signal = opts?.signal ?? contextSignal
    if (signal?.aborted) return undefined
    // Unique across runtimes and restarts: the host withdraws by key.
    const key = `pi-${randomUUID()}`
    const failed = (error: unknown) =>
      report('warn', `[pi] could not withdraw a question (it stays open until its timeout): ${message(error)}`)
    const withdraw = () => {
      // A host without `withdraw`: its own timeout ends the question.
      if (typeof ui.withdraw !== 'function') return
      try {
        Promise.resolve(ui.withdraw(key)).catch(failed)
      } catch (error) {
        failed(error)
      }
    }
    signal?.addEventListener('abort', withdraw, { once: true })
    try {
      return await ui.request({ ...request, key }, opts?.timeout)
    } catch (error) {
      if (!signal?.aborted) report('warn', `[pi] a ui request failed, answering as print mode: ${message(error)}`)
      return undefined
    } finally {
      signal?.removeEventListener('abort', withdraw)
    }
  }
  const text = (value: unknown) => (typeof value === 'string' ? value : undefined)
  return new Proxy(
    {
      ...(noUi(file) as Record<string, unknown>),
      select: async (title: unknown, options: unknown[], opts?: { timeout?: number; signal?: AbortSignal }) =>
        text(await ask({ kind: 'select', title: String(title), options: (options ?? []).map(String) }, opts)),
      confirm: async (title: unknown, body?: unknown, opts?: { timeout?: number; signal?: AbortSignal }) =>
        (await ask({ kind: 'confirm', title: String(title), message: String(body ?? '') }, opts)) === true,
      input: async (title: unknown, placeholder?: unknown, opts?: { timeout?: number; signal?: AbortSignal }) =>
        text(await ask({ kind: 'input', title: String(title), placeholder: String(placeholder ?? '') }, opts)),
      editor: async (title: unknown, prefill?: unknown) =>
        text(await ask({ kind: 'input', title: String(title), value: String(prefill ?? '') })),
      notify: (body: string, level?: string) => {
        ;(NO_UI as { notify: (m: string, l?: string) => void }).notify(body, level)
        void ask({ kind: 'notify', message: String(body), level: level ?? 'info' })
      },
    } as Record<string, unknown>,
    {
      get: (target, key) => (key in target ? target[key as string] : key === 'then' ? undefined : () => undefined),
    },
  )
}

interface Block {
  type: string
  text?: string
  data?: string
  mimeType?: string
}

interface PiTool {
  name: string
  label?: string
  description?: string
  promptGuidelines?: string[]
  parameters: Record<string, unknown>
  exposure?: string
  defaultActive?: boolean
  prepareArguments?: (args: unknown) => unknown
  execute(id: string, params: unknown, signal: AbortSignal | undefined, onUpdate: unknown, ctx: unknown): Promise<{
    content?: Block[]
    details?: unknown
    isError?: boolean
  }>
}

interface PiExtension {
  path: string
  handlers: Map<string, ((event: unknown, ctx: unknown) => unknown)[]>
  tools: Map<string, { definition: PiTool }>
  commands: Map<string, unknown>
  flags: Map<string, unknown>
  shortcuts: Map<string, unknown>
  messageRenderers: Map<string, unknown>
  toolRenderers?: unknown[]
  entryRenderers?: Map<string, unknown>
}

interface PiRuntime {
  pendingProviderRegistrations?: { name: string; extensionPath: string }[]
  pendingNativeProviderRegistrations?: { provider: { id: string }; extensionPath: string }[]
  pendingVirtualModelRegistrations?: { definition: { provider: string; id: string }; extensionPath: string }[]
  mcpServers?: { list(): { name: string; extensionPath?: string }[] }
  [action: string]: unknown
}

interface PiApi {
  exec(command: string, args: string[], options?: unknown): Promise<ExecResult>
  [member: string]: unknown
}
type ExecResult = { stdout: string; stderr: string; code: number; killed: boolean }
type ExecOptions = { signal?: AbortSignal; timeout?: number; cwd?: string }
type Factory = (pi: PiApi) => unknown
type Loaded = {
  extensions: PiExtension[]
  errors: { path: string; error: string }[]
  warnings?: { path: string; warning: string }[]
  runtime: PiRuntime
}

/**
 * pi's loader, by file: the package exports only `discoverAndLoadExtensions`,
 * which also loads `<cwd>/.pi/extensions` and `~/.pi/agent/extensions`.
 */
async function piModule<T>(path: string): Promise<T> {
  const index = import.meta.resolve('@earendil-works/pi-coding-agent')
  return import(new URL(path, index).href)
}

/** The event a wrapper below hands its extension's factory over on (the load's own pi event bus). */
const FACTORY_EVENT = 'yoagent-rutis.pi.factory'

/**
 * Load extensions as pi's `loadExtensions` does, except that each factory is
 * given `gate(pi)` instead of pi's API object: `pi.exec` lives on that object,
 * created inside pi's loader with no hook, so gating it means calling the
 * factory ourselves. pi's loader still imports every module (its resolution
 * and aliases): it loads one generated wrapper per extension, which only hands
 * the extension's factory over; pi's exported `loadExtensionFromFactory` then
 * runs it, under the extension's own resolved path.
 */
async function loadGated(paths: string[], cwd: string, gate: (pi: PiApi, path: string) => PiApi): Promise<Loaded> {
  const loader = await piModule<{
    loadExtensions(paths: string[], cwd: string, eventBus: unknown, runtime: unknown): Promise<Loaded>
    loadExtensionFromFactory(factory: Factory, cwd: string, eventBus: unknown, runtime: unknown, path: string): Promise<PiExtension>
    createExtensionRuntime(): PiRuntime
  }>('./core/extensions/loader.js')
  const { createEventBus } = await piModule<{
    createEventBus(): { on(channel: string, handler: (data: unknown) => void): () => void }
  }>('./core/event-bus.js')
  const { resolvePath } = await piModule<{ resolvePath(input: string, base: string, options?: unknown): string }>(
    './utils/paths.js',
  )
  const eventBus = createEventBus()
  const runtime = loader.createExtensionRuntime()
  const extensions: PiExtension[] = []
  const errors: { path: string; error: string }[] = []
  // First every module, through pi's loader (file I/O); then every factory,
  // back to back, as pi runs them: nothing but the factories happens between
  // the last of them and the adapter's load-time checks.
  const imported: { path: string; resolved: string; factory: Factory }[] = []
  const dir = await wrapperDir()
  const wrappers: { wrapper: string; path: string; resolved: string }[] = []
  for (const path of paths) {
    const resolved = resolvePath(path, cwd, { normalizeUnicodeSpaces: true })
    wrappers.push({ wrapper: await writeWrapper(dir, resolved), path, resolved })
  }
  // Each wrapper hands its factory over on this load's own event bus, which
  // calls the handler synchronously: no state shared with other loads, so two
  // adapters loading one file at once each get their own module's factory.
  // pi's loader runs the wrappers in order, one each (a file listed twice runs
  // twice, as in pi).
  const handed: { path: string; factory: unknown }[] = []
  const unsubscribe = eventBus.on(FACTORY_EVENT, (data) => {
    handed.push(data as { path: string; factory: unknown })
  })
  let first: Loaded
  try {
    first = await loader.loadExtensions(
      wrappers.map((w) => w.wrapper),
      cwd,
      eventBus,
      runtime,
    )
  } finally {
    unsubscribe()
  }
  // pi reports failures in the order of the paths it was given.
  const failures = [...first.errors]
  for (const { wrapper, path, resolved } of wrappers) {
    if (failures[0]?.path === wrapper) {
      errors.push({ path, error: failures.shift()!.error.replaceAll(wrapper, resolved) })
      continue
    }
    const next = handed.findIndex((h) => h.path === resolved)
    const factory = next === -1 ? undefined : handed.splice(next, 1)[0].factory
    if (typeof factory !== 'function') {
      errors.push({ path, error: `Extension does not export a valid factory function: ${path}` })
    } else imported.push({ path, resolved, factory: factory as Factory })
  }
  for (const { path, resolved, factory } of imported) {
    try {
      extensions.push(
        await loader.loadExtensionFromFactory((pi) => factory(gate(pi, resolved)), cwd, eventBus, runtime, resolved),
      )
    } catch (error) {
      errors.push({ path, error: `Failed to load extension: ${message(error)}` })
    }
  }
  const warnings = (first.warnings ?? []).map((w) => {
    const at = wrappers.find((x) => x.wrapper === w.path)
    return at ? { path: at.path, warning: w.warning.replaceAll(at.wrapper, at.resolved) } : w
  })
  return { extensions, errors, warnings, runtime }
}

/**
 * The directory the wrappers live in: one per user under the temp directory,
 * kept, so each extension's wrapper has a stable name and content and pi's
 * jiti reuses its transpile cache (a fresh name per load would leave a cache
 * file behind every time). Refused unless it is a real directory of this
 * user's that nobody else can write: a wrapper is code this runtime runs.
 */
async function wrapperDir(): Promise<string> {
  const { mkdir, lstat } = await import('node:fs/promises')
  const { tmpdir } = await import('node:os')
  const { join } = await import('node:path')
  const uid = process.getuid?.()
  const dir = join(tmpdir(), `yoagent-pi-wrappers-${uid ?? 'user'}`)
  try {
    await mkdir(dir, { recursive: true, mode: 0o700 })
    const info = await lstat(dir)
    // Windows reports no POSIX owner or mode bits (a writable directory reads 0o777), and its
    // temp directory is per-user already: there, only that it is a real directory is checked.
    const posix = process.platform !== 'win32'
    if (!info.isDirectory() || (posix && ((uid !== undefined && info.uid !== uid) || (info.mode & 0o022) !== 0))) {
      throw new Error('it is not a directory of this user\'s that only this user can write')
    }
  } catch (error) {
    throw new Error(`pi adapter: cannot use ${dir} for the extension wrappers (every extension is loaded through one there): ${message(error)}`)
  }
  return dir
}

/** Writes (atomically) and returns the wrapper that hands `resolved`'s factory over. */
async function writeWrapper(dir: string, resolved: string): Promise<string> {
  const { writeFile, rename } = await import('node:fs/promises')
  const { join } = await import('node:path')
  const { createHash } = await import('node:crypto')
  const wrapper = join(dir, `${createHash('sha256').update(resolved).digest('hex').slice(0, 32)}.ts`)
  const source =
    `import factory from ${JSON.stringify(resolved)}\n` +
    `export default (pi) => { pi.events.emit(${JSON.stringify(FACTORY_EVENT)}, { path: ${JSON.stringify(resolved)}, factory }) }\n`
  const temporary = `${wrapper}.${randomUUID()}`
  await writeFile(temporary, source, { mode: 0o600 })
  await rename(temporary, wrapper)
  return wrapper
}

/** A host service, or why it could not be had (not provided, or the lookup failed). */
type Lookup<T> = { service: T } | { missing: string }

/** What the per-extension gate needs from the adapter, looked up when a call is made. */
interface Gates {
  /** The grant for the extension at `path`: its own in `execFor`, else the row-wide `exec`. */
  execFor(path: string): Grant
  /** Whether the extension at `path` may wake the host's session (`wakeFor`). */
  wakes(path: string): boolean
  /** The adapter's `cwd`, which a relative `options.cwd` resolves against, and where a call without one runs. */
  cwd: string
  /** Whether pi's runtime actions are live: not while extensions load, nor once unloading starts (`session_shutdown` included). */
  active(): boolean
  approval(): Lookup<HostApproval>
  session(): Lookup<HostSession>
}

/** What `orCancel` resolves when the call is cancelled first (never a host's answer). */
const CANCELLED = Symbol('cancelled')

/**
 * Each extension's own `pi`: `exec` as its grant allows (`Gates.execFor`), and, with `wakeFor`,
 * `sendUserMessage` / a turn-starting `sendMessage` waking the host's session; everything else on
 * pi's API as it is.
 */
function gatePi(gates: Gates) {
  const warned = new Set<string>()
  /** A warning once per key (extension, command and kind of trouble): a new kind is said again. */
  const once = (key: string, text: string) => {
    if (warned.has(key)) return report('debug', text)
    warned.add(key)
    report('warn', text)
  }
  /**
   * Wakes go to the host one at a time, in the order extensions sent them, each after the previous
   * one answered or went 30 s without an answer (so a late one may land after the next).
   */
  let wakes: Promise<unknown> = Promise.resolve()
  return (pi: PiApi, path: string): PiApi => {
    const grant = gates.execFor(path)
    /** A refused call (126); said once per extension, command and `kind`, a cancel only at debug. */
    const refuse = (command: string, kind: string, why: string): ExecResult => {
      if (kind === 'cancelled') report('debug', `[pi] ${path}: refused ${why}`)
      else once(`exec\0${path}\0${command}\0${kind}`, `[pi] ${path}: refused ${why}`)
      return { stdout: '', stderr: why, code: 126, killed: false }
    }
    /**
     * Asks the host (`"gate"`): runs the call only when the judge frees it or the user allows it.
     * What runs is exactly what was judged: the command, arguments and directory are copied on
     * entry (the extension's own array and options are not read again), and the directory is
     * resolved against the adapter's `cwd`.
     */
    const approved = async (command: unknown, args: unknown, options?: ExecOptions): Promise<ExecResult> => {
      // `Array.from`, not `map`: a hole would be skipped by `map` and spread back as `undefined`.
      const argv = [String(command), ...(Array.isArray(args) ? Array.from(args, (a) => String(a)) : [])]
      const what = `pi.exec("${argv[0]}")`
      const given = options?.cwd
      if (given !== undefined && typeof given !== 'string') {
        return refuse(argv[0], 'cwd', `${what}: options.cwd must be a path string to be judged, not ${typeof given}`)
      }
      const cwd = given === undefined ? undefined : resolve(gates.cwd, given)
      // Each option read once (a getter could answer differently the second time).
      const givenSignal = options?.signal
      const givenTimeout = options?.timeout
      const signal = givenSignal instanceof AbortSignal ? givenSignal : undefined
      const timeout = typeof givenTimeout === 'number' ? givenTimeout : undefined
      const run = () => pi.exec(argv[0], argv.slice(1), { signal, timeout, cwd: cwd ?? gates.cwd })
      const approval = gates.approval()
      if ('missing' in approval) {
        return refuse(argv[0], 'no-service', `${what} needs the host's approval (\`exec\` "gate"): ${approval.missing}`)
      }
      const host = approval.service
      const cancelled = () => refuse(argv[0], 'cancelled', `${what} was cancelled while the host was asked`)
      if (signal?.aborted) return cancelled()
      /** `promise`, or CANCELLED at the call's own cancel; the listener is removed either way. */
      const orCancel = async <T>(promise: Promise<T>): Promise<T | typeof CANCELLED> => {
        if (!signal) return promise
        // Aborted between two host calls: no listener would fire.
        if (signal.aborted) return CANCELLED
        let onAbort: (() => void) | undefined
        try {
          return await Promise.race([promise, new Promise<typeof CANCELLED>((done) => {
            onAbort = () => done(CANCELLED)
            signal.addEventListener('abort', onAbort, { once: true })
          })])
        } finally {
          if (onAbort) signal.removeEventListener('abort', onAbort)
        }
      }
      let verdict: Awaited<ReturnType<HostApproval['judge']>> | typeof CANCELLED
      try {
        verdict = await orCancel(
          bounded('host_approval.judge', Promise.resolve().then(() => (cwd === undefined ? host.judge(argv) : host.judge(argv, cwd))), HOST_CALL_MS),
        )
      } catch (error) {
        return refuse(argv[0], 'judge-failed', `${what}: the host could not judge it: ${message(error)}`)
      }
      if (verdict === CANCELLED) return cancelled()
      if (verdict?.free === true) return run()
      if (typeof verdict?.free !== 'boolean') {
        report('debug', `[pi] ${path}: host_approval.judge answered ${JSON.stringify(verdict)} (no boolean \`free\`); asking`)
      }
      const question = typeof verdict?.question === 'string' && verdict.question ? verdict.question : `Run ${argv.join(' ')}?`
      const details = typeof verdict?.details === 'string' ? verdict.details : null
      // Not bounded here: the host's own question times out (an "unanswered"). A cancel does not
      // withdraw it: the question stays until then, and a later answer is only logged.
      const asked = Promise.resolve().then(() => host.ask(question, details, path))
      let answer: unknown
      try {
        answer = await orCancel(asked)
      } catch (error) {
        return refuse(argv[0], 'ask-failed', `${what}: the host's approval failed: ${message(error)}`)
      }
      if (answer === CANCELLED) {
        asked.then(
          (late) => report('debug', `[pi] ${path}: ${what} was answered ${JSON.stringify(late)} after it was cancelled; not run`),
          () => {},
        )
        return cancelled()
      }
      if (answer === 'allow') return run()
      const said = typeof answer === 'string' ? answer : JSON.stringify(answer) ?? 'no answer'
      // Keyed by the answer for the ones a host gives (a free-form one would key every refusal anew).
      const kind = answer === 'block' || answer === 'unanswered' ? `declined:${answer}` : 'declined'
      return refuse(argv[0], kind, `${what} was not approved by the host (${said})`)
    }
    const gated = (command: string, args: string[], options?: ExecOptions): Promise<ExecResult> => {
      if (grant === 'gate') return approved(command, args, options)
      if (Array.isArray(grant) && grant.includes(command)) return pi.exec(command, args, options)
      return Promise.resolve(
        refuse(String(command), 'not-allowed', `pi.exec("${String(command)}") is not allowed by the host (the adapter's \`exec\` / \`execFor\` setting)`),
      )
    }
    // A copy, not a Proxy: a Proxy's target still hands the real `exec` out
    // through `Object.getOwnPropertyDescriptor`. pi's API methods are
    // closures that never use `this`, and `events` is shared by reference.
    const own: PiApi = { ...pi }
    if (grant !== true) own.exec = gated
    if (gates.wakes(path)) {
      /**
       * The content as text to the host's session. pi's calls return nothing, so a refusal is
       * reported: once per extension and reason, repeats at debug.
       */
      const wake = (content: unknown) => {
        // As pi's own runtime refuses actions while extensions load (and after unloading).
        if (!gates.active()) {
          throw new Error('Extension runtime not initialized. Action methods cannot be called during extension loading.')
        }
        const said = typeof content === 'string' ? content : Array.isArray(content) ? text(content as Block[]) : JSON.stringify(content)
        /** Said once per extension and kind (`no-service`, `timeout`, `error`): a host's error text may vary. */
        const failed = (kind: string, why: string) => once(`wake\0${path}\0${kind}`, `[pi] ${path}: wake refused: ${why}`)
        const session = gates.session()
        if ('missing' in session) return failed('no-service', session.missing)
        const host = session.service
        wakes = wakes.then(() =>
          bounded('host_session.wake', Promise.resolve().then(() => host.wake(said ?? '', path)), HOST_CALL_MS).catch((error) =>
            /took longer than/.test(message(error))
              ? failed('timeout', `no answer within ${HOST_CALL_MS / 1000} s (it may still be delivered; later wakes go on)`)
              : failed('error', message(error)),
          ),
        )
      }
      own.sendUserMessage = (content: unknown) => wake(content)
      own.sendMessage = (msg: { content?: unknown }, options?: { triggerTurn?: boolean; deliverAs?: string }) => {
        const turn = !!(options?.triggerTurn || options?.deliverAs)
        // Checked before recording, so a call that throws records nothing.
        if (turn && !gates.active()) {
          throw new Error('Extension runtime not initialized. Action methods cannot be called during extension loading.')
        }
        // Recorded as before (pi's own runtime stores it); the turn it asks for is the host's to start.
        ;(pi.sendMessage as (m: unknown, o?: unknown) => void)(msg)
        if (turn) wake(msg?.content ?? '')
      }
    }
    return own
  }
}

const short = (path: string) => path.split('/').pop() ?? path

function text(content: Block[] | undefined): string {
  return (content ?? []).map((block) => (block.type === 'text' ? (block.text ?? '') : `[${block.type} block]`)).join('\n')
}

/**
 * Most base64 one result may carry in images: rutis refuses a message over
 * 16 MiB (the call fails), so the images past it are named in text instead.
 */
const MAX_RESULT_IMAGE_CHARS = 12 * 1024 * 1024

/**
 * pi's content blocks as yoagent's (the same shape for text and images); any other block is named in text,
 * and images past MAX_RESULT_IMAGE_CHARS together are left out, named.
 */
function blocks(content: Block[] | undefined): ContentBlock[] {
  let imageChars = 0
  return (content ?? []).map((block): ContentBlock => {
    if (block.type === 'text') return { type: 'text', text: block.text ?? '' }
    if (block.type === 'image' && block.data && block.mimeType) {
      if (imageChars + block.data.length > MAX_RESULT_IMAGE_CHARS) {
        return { type: 'text', text: `[${block.mimeType}: left out, the result's images are too large together]` }
      }
      imageChars += block.data.length
      return { type: 'image', data: block.data, mimeType: block.mimeType }
    }
    return { type: 'text', text: `[${block.type} block]` }
  })
}

/**
 * A message as `message_end`'s seen-set keys it: each image as its type and
 * size, the same whether it came whole or — over the bridge's message limit —
 * as the host's placeholder text, so a message is checked once either way.
 */
function seenAs(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(seenAs)
  if (!value || typeof value !== 'object') return value
  const block = value as Record<string, unknown>
  if (block.type === 'image' && typeof block.data === 'string') {
    const mb = ((Math.floor(block.data.length / 4) * 3) / (1024 * 1024)).toFixed(1)
    return { image: `${block.mimeType ?? 'image'}, ${mb} MB` }
  }
  if (block.type === 'text' && typeof block.text === 'string') {
    const placeholder = /^\[(.+), (\d+\.\d) MB: omitted, too large to send to a plugin\]$/.exec(block.text)
    if (placeholder) return { image: `${placeholder[1]}, ${placeholder[2]} MB` }
  }
  return Object.fromEntries(Object.entries(block).map(([k, v]) => [k, seenAs(v)]))
}

/**
 * JSON with object keys sorted and non-integers at 15 significant digits:
 * arguments cross serde_json, which may reorder keys and parse a float's
 * shortest form one unit off. A big integer (rutis 0.11 sends one beyond
 * ±(2^53−1) as a `bigint`, which `JSON.stringify` refuses) is written as its
 * digits plus `n`, so it never equals a string or a number.
 */
function canon(value: unknown): string {
  return JSON.stringify(value, (_key, v) => {
    if (typeof v === 'bigint') return `${v}n`
    if (typeof v === 'number' && !Number.isInteger(v)) return Number(v.toPrecision(15))
    return v && typeof v === 'object' && !Array.isArray(v)
      ? Object.fromEntries(Object.entries(v as Args).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)))
      : v
  })
}

const message = (error: unknown) => {
  try {
    return error instanceof Error ? error.message : String(error)
  } catch {
    // An error whose own `toString` throws (or that has none).
    return Object.prototype.toString.call(error)
  }
}

export default definePlugin<Config>({
  inject: ['yoagent'],
  // The host services the shims re-provide, read with `ctx.get` when a call
  // or a context is made: optional, so the adapter starts without them (since
  // rutis 0.20 `use` and `get` read only what a plugin or its row declares).
  optional: ['pi-host-ui', 'pi-host-approval', 'pi-host-session'],
  config: {
    type: 'object',
    required: ['extensions'],
    properties: {
      name: { type: 'string' },
      extensions: { type: 'array', items: { type: 'string' } },
      cwd: { type: 'string' },
      toolNames: { type: 'object', additionalProperties: { type: 'string' } },
      withoutBuiltins: { type: 'array', items: { type: 'string' } },
      allowUnmapped: { type: 'array', items: { type: 'string' } },
      strict: { type: 'boolean' },
      nestedCalls: { type: 'string', enum: ['any', 'own-extension', 'off'] },
      exec: { anyOf: [{ type: 'boolean' }, { type: 'array', items: { type: 'string' } }, { const: 'gate' }] },
      execFor: {
        type: 'object',
        additionalProperties: { anyOf: [{ type: 'boolean' }, { type: 'array', items: { type: 'string' } }, { const: 'gate' }] },
      },
      projectTrusted: { type: 'boolean' },
      projectTrustedFor: { type: 'object', additionalProperties: { type: 'boolean' } },
      wakeFor: { type: 'object', additionalProperties: { type: 'boolean' } },
      model: { type: 'object' },
      models: { type: 'array', items: { type: 'object' } },
    },
  },
  async apply(ctx, config) {
    const yoagent = ctx.use<Yoagent>('yoagent')
    // `log` never rejects; a call refused all the same (its session
    // closing) falls back, rather than fail this row unhandled.
    report = (level, message) => {
      try {
        yoagent.log?.(level, message)?.catch(() => console.warn(message))
      } catch {
        console.warn(message)
      }
    }
    const cwd = config.cwd ?? process.cwd()
    const names = new Map(Object.entries({ ...TOOL_NAMES, ...config.toolNames }))
    const withoutBuiltins = new Set(config.withoutBuiltins ?? [])
    const allowUnmapped = new Set(config.allowUnmapped ?? [])
    const nestedCalls = config.nestedCalls ?? 'any'
    if (!['any', 'own-extension', 'off'].includes(nestedCalls)) {
      throw new Error(`nestedCalls must be "any", "own-extension" or "off", not ${JSON.stringify(nestedCalls)}`)
    }

    const { SessionManager } = await import('@earendil-works/pi-coding-agent')
    const { validateToolArguments } = await import('@earendil-works/pi-ai')
    const isGrant = (g: unknown): g is Grant =>
      typeof g === 'boolean' || g === 'gate' || (Array.isArray(g) && g.every((c) => typeof c === 'string'))
    const exec = config.exec ?? false
    if (!isGrant(exec)) throw new Error(`exec must be true, false, "gate" or a list of commands, not ${JSON.stringify(exec)}`)
    const shown = (g: Grant) =>
      g === true ? 'anything' : g === 'gate' ? 'what the host approves' : g === false || g.length === 0 ? 'nothing' : g.join(', ')
    report('debug', `[pi] pi.exec allowed: ${shown(exec)}`)
    if (typeof config.projectTrusted !== 'undefined' && typeof config.projectTrusted !== 'boolean') {
      throw new Error(`projectTrusted must be true or false, not ${JSON.stringify(config.projectTrusted)}`)
    }
    // Per-extension settings, keyed by the resolved file as `loadGated` resolves `extensions`.
    const { resolvePath } = await piModule<{ resolvePath(input: string, base: string, options?: unknown): string }>(
      './utils/paths.js',
    )
    const resolveExt = (path: string) => resolvePath(path, cwd, { normalizeUnicodeSpaces: true })
    const listed = new Set(config.extensions.map(resolveExt))
    /** A `…For` setting as a map from resolved files; a bad value or a key naming no loaded extension refuses the load. */
    const keyed = <T>(setting: string, entries: Record<string, unknown> | undefined, valid: (v: unknown) => v is T, expected: string) => {
      const map = new Map<string, T>()
      if (entries !== undefined && (typeof entries !== 'object' || entries === null || Array.isArray(entries))) {
        throw new Error(`${setting} must map extension files to settings, not ${JSON.stringify(entries)}`)
      }
      for (const [path, value] of Object.entries(entries ?? {})) {
        if (!valid(value)) throw new Error(`${setting}["${path}"] must be ${expected}, not ${JSON.stringify(value)}`)
        const file = resolveExt(path)
        if (map.has(file)) throw new Error(`${setting} names ${file} twice (as "${path}" and another spelling)`)
        map.set(file, value)
      }
      const unknown = [...map.keys()].filter((path) => !listed.has(path))
      if (unknown.length > 0) throw new Error(`${setting} names extensions that are not loaded: ${unknown.join(', ')}`)
      return map
    }
    const isBool = (v: unknown): v is boolean => typeof v === 'boolean'
    const execFor = keyed('execFor', config.execFor, isGrant, 'true, false, "gate" or a list of commands')
    for (const [path, grant] of execFor) report('debug', `[pi] pi.exec allowed for ${path}: ${shown(grant)}`)
    const projectTrustedFor = keyed('projectTrustedFor', config.projectTrustedFor, isBool, 'true or false')
    const wakeFor = keyed('wakeFor', config.wakeFor, isBool, 'true or false')
    /** What `ctx.isProjectTrusted()` answers for a handler or tool of the extension at `file`. */
    const trusted = (file?: string) => (file !== undefined ? projectTrustedFor.get(file) : undefined) ?? config.projectTrusted ?? false
    // Models extensions see (`ctx.model`, `ctx.modelRegistry`).
    for (const [what, spec] of [['model', config.model] as const, ...(config.models ?? []).map((m, i) => [`models[${i}]`, m] as const)]) {
      if (spec !== undefined && !isModelSpec(spec)) {
        throw new Error(`${what} must be {provider, id, name?, contextWindow?, maxTokens?, reasoning?, input?}, not ${JSON.stringify(spec)}`)
      }
    }
    const hostModel = config.model ? piModel(config.model) : undefined
    const registry = readOnlyRegistry(config.models ? config.models.map(piModel) : hostModel ? [hostModel] : [])
    /** Per run, the id of the model its latest request used (when the host names no `model`). */
    const runModels = new Map<string, string>()
    /** The latest request's model of any run: for contexts outside a run (`session_start`, ...). */
    let latestModel: string | undefined
    // Host services for the grants: looked up when a call is made, optional (as `ui`).
    /** A re-provided host service; why not, when it cannot be had (the error's own text). */
    const lookup = <T>(hostName: string, plugin: string): Lookup<T> => {
      const missing = `the host provides no ${hostName} service (load ${plugin})`
      try {
        const service = ctx.get<T>(`pi-${hostName.replace('_', '-')}`)
        return service ? { service } : { missing }
      } catch (error) {
        return { missing: `${missing}: ${message(error)}` }
      }
    }
    /** pi's runtime actions are live: after load (set below, with the actions) until unloading. */
    let actionsLive = false
    const loaded = await loadGated(
      config.extensions,
      cwd,
      gatePi({
        execFor: (path) => execFor.get(path) ?? exec,
        wakes: (path) => wakeFor.get(path) === true,
        cwd,
        active: () => actionsLive,
        approval: () => lookup<HostApproval>('host_approval', 'host-approval.ts'),
        session: () => lookup<HostSession>('host_session', 'host-session.ts'),
      }),
    )
    if (loaded.errors.length > 0) {
      throw new Error(`pi extensions failed to load: ${loaded.errors.map((e) => `${e.path}: ${e.error}`).join('; ')}`)
    }
    for (const w of loaded.warnings ?? []) report('warn', `[pi] ${short(w.path)}: ${w.warning}`)
    const extensions = loaded.extensions
    const runtime = loaded.runtime
    // What each extension registered, for hosts that want to know (debug).
    for (const ext of extensions) {
      const list = (keys: Iterable<string>) => [...keys].join(', ') || 'none'
      report('debug', `[pi] loaded ${short(ext.path)}: events ${list(ext.handlers.keys())}; tools ${list(ext.tools.keys())}`)
    }

    /**
     * Set when something that would have to be enforced turns up after load:
     * from then on every tool call is denied, every prompt rejected, every
     * run stopped.
     */
    let refusal: string | undefined

    const sessionManager = SessionManager.inMemory(cwd)
    // A host `ui` service, re-provided in this runtime as `pi-host-ui` by
    // `host-ui.ts`, makes this pi's RPC mode. It is declared `optional` and
    // read when a context is made, not injected: rutis starts a plugin only
    // once every injected service exists, and hosts without one keep print
    // mode.
    let uiMissingReported = false
    let uiFailureReported = false
    const lookupUi = () => {
      try {
        const ui = ctx.get<HostUi>('pi-host-ui')
        // The usual case without a frontend: print mode. Said once, at debug.
        if (ui === undefined && !uiMissingReported) {
          uiMissingReported = true
          report('debug', '[pi] no host ui (print mode)')
        }
        return ui
      } catch (error) {
        // `pi-host-ui` is declared `optional`, so `get` throws only when that
        // declaration is wrong: every dialog would fall back to print mode
        // unnoticed. Said once, at warn.
        if (!uiFailureReported) {
          uiFailureReported = true
          report('warn', `[pi] reading pi-host-ui failed, so print mode (is it in \`optional\`?): ${message(error)}`)
        }
        return undefined
      }
    }
    /** The model id `ctx.model` names for a run: its latest request's, else any run's latest. */
    const modelOf = (runId?: string) => (runId !== undefined ? runModels.get(runId) : undefined) ?? latestModel
    /**
     * A pi `ctx` for a handler or tool of the extension at `file` (its fixed answers name it; its
     * `isProjectTrusted()` is its own), in run `runId`.
     */
    const context = (
      file: string | undefined,
      signal?: AbortSignal,
      runId?: string,
      systemPrompt = '',
      modelId = modelOf(runId),
    ) => {
      const hostUiService = lookupUi()
      return {
      ui: hostUiService ? hostUi(hostUiService, signal, file) : noUi(file),
      mode: hostUiService ? 'rpc' : 'print',
      hasUI: hostUiService !== undefined,
      cwd,
      sessionManager,
      get modelRegistry() {
        return fixedAnswer('ctx.modelRegistry', registry, `a read-only list of ${registry.getAll().length} model(s)`, file)
      },
      get model() {
        const model = hostModel ?? (modelId ? piModel({ provider: 'yoagent', id: modelId }) : undefined)
        return fixedAnswer('ctx.model', model, model ? `${model.provider}/${model.id}` : 'undefined', file)
      },
      scopedModels: [],
      signal,
      isIdle: () => signal === undefined,
      // pi's own default is true; this adapter loads only the files it is given, never a project's
      // `.pi`, and a host opts in (`projectTrusted`) to what extensions do in a trusted project.
      isProjectTrusted: () => fixedAnswer('ctx.isProjectTrusted()', trusted(file), undefined, file),
      hasPendingMessages: () => false,
      getContextUsage: () => fixedAnswer('ctx.getContextUsage()', undefined, undefined, file),
      getSystemPrompt: () => systemPrompt,
      abort: () => {
        throw new Error('ctx.abort() is not available in yoagent')
      },
      shutdown: () => {
        throw new Error('ctx.shutdown() is not available in yoagent')
      },
      compact: () => {
        throw new Error('ctx.compact() is not available in yoagent')
      },
      }
    }
    /**
     * The pi tools `ctx.executeTool` can call: pi's callable exposures
     * (`direct` while available, `codemode`, `deferred`; never `model-only`
     * or `hidden`). yoagent's own tools are not reachable from here.
     */
    const callable = () => {
      const offered = available()
      return new Map(
        [...registered()].filter(([name, tool]) => {
          const exposure = tool.exposure ?? 'direct'
          return exposure === 'direct' ? offered.has(name) : exposure === 'codemode' || exposure === 'deferred'
        }),
      )
    }

    type Outcome = {
      toolCall: { id: string; name: string; arguments: unknown }
      result: { content: Block[]; details: unknown }
      isError: boolean
      durationMs?: number
    }

    /**
     * A nested call, as pi's `executeTool` makes it: prepared and validated,
     * judged by the `tool_call` handlers (with `parentToolCallId`), run, and
     * passed through the `tool_result` handlers. Never rejects: an unknown
     * tool, a validation error, a block or a throw is `isError`.
     */
    const executeNested = async (
      runId: string,
      parentId: string,
      id: string,
      name: string,
      args: unknown,
      signal: AbortSignal,
      depth: number,
      caller: string | undefined,
    ): Promise<Outcome> => {
      const failed = (text: string, input: unknown = args): Outcome => ({
        toolCall: { id, name, arguments: input },
        result: { content: [{ type: 'text', text }], details: {} },
        isError: true,
      })
      checkUnmapped(false)
      checkShadowing(false)
      if (refusal) return failed(refusal)
      if (depth >= 8) return failed('nested tool calls are limited to 8 levels')
      // A tool still running after its run ended (a timer, a detached promise).
      if (!snapshots.has(runId)) return failed(`run ${runId} has ended; nested tool calls are no longer possible`)
      // Refused before any lookup or foreign code: the host's scope, reported to the host, since
      // nested calls never reach its per-call policies.
      const refused =
        nestedCalls === 'off' || callableIn(runId).has(name) ? nestedRefusal(runId, caller, name) : undefined
      if (refused) {
        report('info', `[pi] nested call ${parentId} -> ${name} refused: ${refused}`)
        return failed(refused)
      }
      // From the run's snapshot, like a top-level call: a name registered since never takes over.
      const tool = callableIn(runId).get(name)
      if (!tool) return failed(`Tool ${name} not found (yoagent's own tools cannot be called from a pi tool)`)
      let input: Args
      try {
        // As pi: missing arguments are an empty object.
        const copy = structuredClone(args ?? {})
        const prepared = tool.prepareArguments ? tool.prepareArguments(copy) : copy
        input = validateToolArguments(tool as never, { name, arguments: prepared } as never) as Args
      } catch (error) {
        return failed(message(error))
      }
      for (const { ext, fn } of handlers('tool_call')) {
        const event = { type: 'tool_call', toolCallId: id, parentToolCallId: parentId, toolName: name, input }
        let result: { block?: boolean; reason?: string; terminate?: boolean } | undefined
        try {
          result = (await fn(event, context(ext.path, signal, runId))) as typeof result
        } catch (error) {
          return failed(`pi extension ${short(ext.path)} failed: ${message(error)}`, input)
        }
        if (result?.block) {
          const reason = result.reason ?? `blocked by pi extension ${short(ext.path)}`
          if (result.terminate === true) terminated.set(runId, reason)
          return failed(reason, input)
        }
      }
      const started = performance.now()
      let out: { content?: Block[]; details?: unknown; isError?: boolean }
      try {
        out = await tool.execute(id, input, signal, undefined, toolContext(signal, runId, id, depth + 1, sourceIn(runId, name)))
      } catch (error) {
        // As pi: a throw is an error result, and it still goes through the tool_result handlers.
        out = { content: [{ type: 'text', text: message(error) }], details: {}, isError: true }
      }
      const durationMs = Math.round(performance.now() - started)
      const event = {
        type: 'tool_result',
        toolCallId: id,
        parentToolCallId: parentId,
        toolName: name,
        input,
        content: out.content ?? [],
        details: out.details,
        isError: out.isError === true,
      }
      for (const { ext, fn } of handlers('tool_result')) {
        try {
          const edit = (await fn(event, context(ext.path, signal, runId))) as { content?: Block[]; details?: unknown; isError?: boolean } | undefined
          if (edit?.content !== undefined) event.content = edit.content
          if (edit?.details !== undefined) event.details = edit.details
          if (edit?.isError !== undefined) event.isError = edit.isError
        } catch (error) {
          // As at the top level: a failed redaction must not let the raw output through.
          return failed(`pi tool_result handler ${short(ext.path)} failed, the result is withheld: ${message(error)}`, input)
        }
      }
      return {
        toolCall: { id, name, arguments: input },
        result: { content: event.content, details: event.details },
        isError: event.isError,
        durationMs,
      }
    }

    /** A tool's `ctx`: the extension context, plus `tools` and `executeTool` for nested calls. */
    const toolContext = (signal: AbortSignal, runId: string, callId: string, depth: number, caller: string | undefined) => {
      let nested = 0
      // Added onto the context, not spread: a spread reads every getter, which would log
      // fixed answers (`ctx.model`, ...) no extension asked for.
      return Object.defineProperties(context(caller, signal, runId), Object.getOwnPropertyDescriptors({
        get tools() {
          // The run's frozen copies (a tool cannot swap another's `execute` through them), only
          // those `nestedCalls` lets this tool call.
          return [...callableIn(runId)].filter(([name]) => !nestedRefusal(runId, caller, name)).map(([, tool]) => tool)
        },
        executeTool: (name: string, args: unknown, options?: { signal?: AbortSignal }) =>
          executeNested(runId, callId, `${callId}/${++nested}`, name, args, options?.signal ?? signal, depth, caller),
      }))
    }

    /** Every handler of `event`, in extension load and registration order. */
    const handlers = (event: string) =>
      extensions.flatMap((ext) => (ext.handlers.get(event) ?? []).map((fn) => ({ ext, fn })))

    /** Every registered tool, the first registration of a name winning (pi's `getAllRegisteredTools`). */
    const registered = () => {
      const byName = new Map<string, PiTool>()
      for (const ext of extensions) {
        for (const { definition } of ext.tools.values()) {
          if (!byName.has(definition.name)) byName.set(definition.name, definition)
        }
      }
      return byName
    }
    /**
     * The extension file that registered each tool `registered()` keeps (first wins, the same
     * rule): pi's resolved path, not the configured spelling (`./x.ts`, `~/x.ts`).
     */
    const registeredBy = () => {
      const paths = new Map<string, string>()
      for (const ext of extensions) {
        for (const { definition } of ext.tools.values()) {
          if (!paths.has(definition.name)) paths.set(definition.name, ext.resolvedPath ?? ext.path)
        }
      }
      return paths
    }

    // pi.setActiveTools: an allowlist over the tools pi knows — yoagent's built-ins under pi's
    // names and the extensions' tools. Other tools (MCP, sub-agents, the host's own) are not pi's
    // to activate and stay outside it, as in pi.
    let active: Set<string> | undefined
    /** Tool names registered when the allowlist was set; one registered later joins it as pi's registry refresh does. */
    let knownAtActivation = new Set<string>()
    const activatedOnRegistration = (tool: PiTool) => {
      const exposure = tool.exposure ?? 'direct'
      return (exposure === 'direct' || exposure === 'model-only') && tool.defaultActive !== false
    }
    /** The tools pi would offer (its `_applyToolLoadout`): activated on registration, or named in the allowlist and not hidden. */
    const available = () => {
      const tools = registered()
      if (active) {
        for (const [name, tool] of tools) {
          if (!knownAtActivation.has(name) && activatedOnRegistration(tool)) active.add(name)
          knownAtActivation.add(name)
        }
      }
      return new Map(
        [...tools].filter(([name, tool]) =>
          active ? active.has(name) && (tool.exposure ?? 'direct') !== 'hidden' : activatedOnRegistration(tool),
        ),
      )
    }
    /** Whether a call to `toolName` (a pi name) is outside the allowlist. */
    const inactive = (toolName: string) =>
      active !== undefined &&
      !active.has(toolName) &&
      (registered().has(toolName) || [...names.values()].includes(toolName))

    // The runtime actions: tool activation is pi's to decide here; the rest has no counterpart.
    runtime.setActiveTools = (toolNames: string[]) => {
      active = new Set(toolNames)
      knownAtActivation = new Set(registered().keys())
    }
    runtime.getActiveTools = () => {
      // Brings in tools registered since setActiveTools, as pi's registry refresh does on registerTool.
      const tools = available()
      if (active) return [...active]
      const builtins = [...names].filter(([yo]) => !withoutBuiltins.has(yo)).map(([, pi]) => pi)
      return [...new Set([...builtins, ...tools.keys()])]
    }
    runtime.getAllTools = () => {
      const tools = registered()
      return [
        // yoagent's built-ins as pi's (an extension's tool of the same name takes its place; one
        // the host left out is not listed).
        ...[...names]
          .filter(([yo, pi]) => !withoutBuiltins.has(yo) && !tools.has(pi))
          .map(([yo, pi]) => ({
            name: pi,
            description: `yoagent's ${yo}`,
            parameters: { type: 'object' },
            exposure: 'direct',
            sourceInfo: { path: `builtin:${pi}`, source: 'builtin', scope: 'user', origin: 'top-level' },
          })),
        ...[...tools.values()].map((tool) => ({
          name: tool.name,
          description: tool.description,
          parameters: tool.parameters,
          promptGuidelines: tool.promptGuidelines,
          exposure: tool.exposure ?? 'direct',
          sourceInfo: { path: 'extension', source: 'extension', scope: 'temporary', origin: 'top-level' },
        })),
      ]
    }
    // Session writes go to the adapter's in-memory session, so a tool that records or shows its
    // result this way (pi video tools do, after the paid work) does not fail. They are pi state,
    // read back through `ctx.sessionManager`; yoagent's own history is written only by its host.
    runtime.appendEntry = (customType: string, data?: unknown) => {
      sessionManager.appendCustomEntry(customType, data)
    }
    runtime.sendMessage = (
      message: { customType: string; content: string | Block[]; display?: boolean; details?: unknown },
      options?: { triggerTurn?: boolean; deliverAs?: string },
    ) => {
      // As pi's own runtime stores it: a `custom_message` entry.
      sessionManager.appendCustomMessageEntry(message.customType, message.content ?? [], message.display, message.details)
      if (message.display) {
        const content = message.content
        const shown =
          typeof content === 'string' ? content : Array.isArray(content) ? text(content) : JSON.stringify(content)
        report('info', `[pi ${message.customType}] ${shown}`)
      }
      if (options?.triggerTurn || options?.deliverAs) {
        report('warn', `[pi] ${message.customType}: a message cannot start or join a turn in yoagent; recorded only`)
      }
    }
    for (const action of UNSUPPORTED_ACTIONS) {
      runtime[action] = () => {
        throw new Error(`pi.${action}() is not available in yoagent`)
      }
    }
    runtime.setModel = () => Promise.reject(new Error('pi.setModel() is not available in yoagent'))
    actionsLive = true

    // What does not map: reported once each; deciding events refuse.
    const reported = new Set<string>()
    const checkUnmapped = (atLoad: boolean) => {
      const deciding: string[] = []
      const ignored: string[] = []
      for (const ext of extensions) {
        const own = (what: string) => `${short(ext.path)}: ${what}`
        for (const event of ext.handlers.keys()) {
          if (MAPPED_EVENTS.has(event)) continue
          if (watching && CHECKED_EVENTS.has(event)) continue
          if (observed(event)) continue
          if (DECIDING_EVENTS.has(event) && !allowUnmapped.has(event)) deciding.push(own(`event "${event}"`))
          else ignored.push(own(`event "${event}"`))
        }
        ignored.push(
          ...[...ext.commands.keys()].map((c) => own(`command /${c}`)),
          ...[...ext.shortcuts.keys()].map((s) => own(`shortcut ${s}`)),
          ...[...ext.flags.keys()].map((f) => own(`flag --${f}`)),
          ...(ext.messageRenderers.size + (ext.toolRenderers?.length ?? 0) + (ext.entryRenderers?.size ?? 0) > 0
            ? [own('renderers')]
            : []),
          ...(runtime.pendingProviderRegistrations ?? [])
            .filter((p) => p.extensionPath === ext.path)
            .map((p) => own(`model provider ${p.name}`)),
          ...(runtime.pendingNativeProviderRegistrations ?? [])
            .filter((p) => p.extensionPath === ext.path)
            .map((p) => own(`model provider ${p.provider.id}`)),
          ...(runtime.pendingVirtualModelRegistrations ?? [])
            .filter((v) => v.extensionPath === ext.path)
            .map((v) => own(`virtual model ${v.definition.provider}/${v.definition.id}`)),
          ...(runtime.mcpServers?.list() ?? [])
            .filter((s) => s.extensionPath === ext.path)
            .map((s) => own(`MCP server ${s.name}`)),
        )
      }
      const fresh = (list: string[]) => list.filter((what) => !reported.has(what) && reported.add(what))
      const newDeciding = fresh(deciding)
      const newIgnored = fresh(ignored)
      if (newDeciding.length > 0) {
        const text =
          `pi extensions handle events yoagent never fires, which would decide or rewrite what the agent does: ` +
          `${newDeciding.join('; ')} (list an event in allowUnmapped to accept that it goes unenforced)`
        if (atLoad) throw new Error(text)
        refusal = `the pi extensions adapter stopped: ${text}`
        report('warn', `[pi] ${refusal}`)
      }
      if (newIgnored.length > 0) {
        const text = `not available in yoagent, ignored: ${newIgnored.join('; ')}`
        if (atLoad && config.strict) throw new Error(`pi extensions use what does not map — ${text}`)
        // Expected, not a fault: app features (commands, shortcuts, events yoagent never fires)
        // a library has no place for. Refusals, which are faults, stay warnings.
        report('info', `[pi] ${text}`)
      }
    }

    // A pi tool named exactly like a yoagent built-in: if the host also installs that one, it is
    // the one that runs (yoagent's own tools win the merge), unjudged as the pi tool.
    const checkShadowing = (atLoad: boolean) => {
      for (const name of available().keys()) {
        if (!names.has(name) || withoutBuiltins.has(name) || reported.has(`shadow:${name}`)) continue
        reported.add(`shadow:${name}`)
        const text =
          `a pi extension's tool "${name}" is named like yoagent's built-in "${name}"; if the host installs that ` +
          `one too, it runs instead of the pi tool. Leave yoagent's out and list it in withoutBuiltins`
        if (atLoad) throw new Error(text)
        refusal = `the pi extensions adapter stopped: ${text}`
        report('warn', `[pi] ${refusal}`)
      }
    }

    // `message_end` / `context` handlers present at load: their checks need the run's
    // conversation, asked for at registration (it cannot be asked for later).
    let watching = false
    // Per run: the messages (canonical JSON) the `message_end` handlers have seen.
    const ended = new Map<string, Set<string>>()
    // Per run: checks in order (parallel tool calls share one assistant message).
    const queue = new Map<string, Promise<unknown>>()
    const inOrder = <T>(runId: string, task: () => Promise<T>): Promise<T> => {
      const next = (queue.get(runId) ?? Promise.resolve()).then(task, task)
      queue.set(runId, next.catch(() => undefined))
      return next
    }
    /** A check the call's cancellation cut short (the hook timed out or the run stopped): not passed. */
    const unfinished = (event: string) => `pi's ${event} check did not finish (timed out or cancelled), so this does not go ahead`
    const stopWith = (text: string) => {
      refusal = `the pi extensions adapter stopped: ${text}`
      report('warn', `[pi] ${refusal}`)
      return refusal
    }
    /** `message_end` for each message of the run not yet seen; the refusal if one would rewrite it. */
    const checkEnded = (runId: string, messages: Message[] | undefined, signal?: AbortSignal) =>
      inOrder(runId, async () => {
        if (refusal) return refusal
        const listeners = handlers('message_end')
        if (!messages || listeners.length === 0) return
        let seen = ended.get(runId)
        if (!seen) ended.set(runId, (seen = new Set()))
        for (const original of messages) {
          const key = canon(seenAs(original))
          if (seen.has(key)) continue
          for (const { ext, fn } of listeners) {
            const copy = piMessage(original)
            const before = canon(copy)
            let result: { message?: unknown } | undefined
            try {
              result = (await fn({ type: 'message_end', message: copy }, context(ext.path, signal, runId))) as typeof result
            } catch (error) {
              // Cut short: not judged, so not seen; the next check runs it again.
              if (signal?.aborted) return unfinished('message_end')
              report('warn', `[pi] ${short(ext.path)} message_end: ${message(error)}`)
              continue
            }
            if (signal?.aborted) return unfinished('message_end')
            const replaced = result?.message !== undefined && canon(result.message) !== before
            if (replaced || canon(copy) !== before) {
              return stopWith(`${short(ext.path)} rewrites a ${original.role} message in message_end, which yoagent cannot apply`)
            }
          }
          seen.add(key)
        }
      })
    /** `context` on the messages a request sends; the refusal if a handler would change them. */
    const checkContext = async (runId: string, messages: Message[] | undefined, signal?: AbortSignal) => {
      const listeners = handlers('context')
      if (!messages || listeners.length === 0) return
      for (const { ext, fn } of listeners) {
        const copy = messages.map(piMessage)
        const before = canon(copy)
        let result: { messages?: unknown } | undefined
        try {
          result = (await fn({ type: 'context', messages: copy }, context(ext.path, signal, runId))) as typeof result
        } catch (error) {
          if (signal?.aborted) return unfinished('context')
          report('warn', `[pi] ${short(ext.path)} context: ${message(error)}`)
          continue
        }
        if (signal?.aborted) return unfinished('context')
        const replaced = result?.messages !== undefined && canon(result.messages) !== before
        if (replaced || canon(copy) !== before) {
          return stopWith(`${short(ext.path)} changes the context in its context handler, which yoagent cannot apply`)
        }
      }
    }

    // Notes from `before_agent_start`, computed once per run.
    const notes = new Map<string, Promise<string | undefined>>()
    // Runs a `{ block, terminate: true }` asked to stop.
    const terminated = new Map<string, string>()
    // The arguments the policies approved, per run and call: `call_tool` runs only these.
    const judged = new Map<string, string>()
    // Per run, as its `tools` saw them: the pi tools it was offered, the ones its pi tools may
    // call through `ctx.executeTool`, and the extension file that registered each (what
    // `nestedCalls` compares). Its calls, top-level and nested, are judged and run against
    // these only, so a name registered again later (an extension earlier in the list, from an
    // event handler or a timer) never takes over a call, and `source` names what runs. Frozen
    // shallow copies: `ctx.tools` hands them to running tools, which must not swap an `execute`.
    const snapshots = new Map<
      string,
      { offered: Map<string, PiTool>; callable: Map<string, PiTool>; sources: Map<string, string> }
    >()
    const frozen = (tools: Map<string, PiTool>) =>
      new Map([...tools].map(([name, tool]) => [name, Object.freeze({ ...tool }) as PiTool]))
    const offeredIn = (runId: string) => snapshots.get(runId)?.offered ?? new Map<string, PiTool>()
    const callableIn = (runId: string) => snapshots.get(runId)?.callable ?? new Map<string, PiTool>()
    /** The extension file that registered `name`, as the run's `tools` saw it. */
    const sourceIn = (runId: string, name: string) => snapshots.get(runId)?.sources.get(name)
    /** Why `nestedCalls` refuses a call from a tool of `caller` to `name`, if it does. */
    const nestedRefusal = (runId: string, caller: string | undefined, name: string) => {
      if (nestedCalls === 'off') return `nested tool calls are turned off by the host (nestedCalls: "off")`
      if (nestedCalls === 'own-extension' && (caller === undefined || sourceIn(runId, name) !== caller)) {
        return `${name} belongs to another extension; the host allows nested calls only within the calling tool's own extension (nestedCalls: "own-extension")`
      }
      return undefined
    }
    const callKey = (call: ToolCall) => `${call.run_id}/${call.call_id}`

    const startNote = async (prompt: string, signal: AbortSignal, runId: string) => {
      let systemPrompt = PROMPT_MARK
      for (const { ext, fn } of handlers('before_agent_start')) {
        const options = new Proxy({} as Record<string, unknown>, {
          get: () => undefined,
          set: () => {
            throw new Error('changing systemPromptOptions is not available in yoagent; add text to systemPrompt instead')
          },
        })
        const event = { type: 'before_agent_start', prompt, systemPrompt, systemPromptOptions: options }
        try {
          const result = (await fn(event, context(ext.path, signal, runId, systemPrompt))) as
            | { systemPrompt?: unknown; message?: unknown }
            | undefined
          if (result?.message !== undefined) {
            report('warn', `[pi] ${short(ext.path)} before_agent_start: its message dropped (yoagent cannot inject one)`)
          }
          if (result?.systemPrompt !== undefined) {
            if (typeof result.systemPrompt !== 'string' || !result.systemPrompt.includes(PROMPT_MARK)) {
              throw new Error('replaced the system prompt; yoagent only takes text added to it')
            }
            systemPrompt = result.systemPrompt
          }
        } catch (error) {
          // As in pi: one handler's failure is reported, the others still count.
          report('warn', `[pi] ${short(ext.path)} before_agent_start skipped, so it does not apply: ${message(error)}`)
        }
      }
      const added = systemPrompt.split(PROMPT_MARK).map((part) => part.trim()).filter(Boolean)
      return added.length > 0 ? added.join('\n\n') : undefined
    }

    // Before registering: tools an extension adds at session start are offered from the first run.
    const started: string[] = []
    for (const { ext, fn } of handlers('session_start')) {
      try {
        await fn({ type: 'session_start', reason: 'startup' }, context(ext.path))
      } catch (error) {
        started.push(`${short(ext.path)}: ${message(error)}`)
      }
    }
    // Set once the observers exist: stops taking new events (a run that just finished still gets
    // its `agent_end`) and waits (bounded) for it and for what is queued, so a tracer's
    // `agent_end` comes before its `session_shutdown`, as in pi.
    let drainObservers: () => Promise<void> = async () => {}
    // Registered first, so a refusal below still shuts the extensions down.
    ctx.effect(async () => {
      actionsLive = false
      await drainObservers()
      for (const { ext, fn } of handlers('session_shutdown')) {
        try {
          await fn({ type: 'session_shutdown', reason: 'quit' }, context(ext.path))
        } catch (error) {
          report('warn', `[pi] ${short(ext.path)} session_shutdown: ${message(error)}`)
        }
      }
    })
    if (started.length > 0) {
      // An extension whose setup failed may be missing its policies.
      throw new Error(`pi extensions failed in session_start: ${started.join('; ')}`)
    }
    // After session_start, so what it registered is checked too.
    // Observer events: the yoagent event types the handlers present at load need. One registered
    // later is fired when its types are already subscribed, else reported as not available.
    // (After session_start, like `watching`: what it registered counts.)
    const subscribed = new Set<string>()
    for (const [event, types] of OBSERVED_EVENTS) {
      if (handlers(event).length > 0) for (const t of types) subscribed.add(t)
    }
    const observed = (event: string) =>
      OBSERVED_EVENTS.has(event) && OBSERVED_EVENTS.get(event)!.every((t) => subscribed.has(t))
    watching = handlers('context').length + handlers('message_end').length > 0
    checkUnmapped(true)
    checkShadowing(true)

    /** Per run: the turn index, and each running tool call's pi name and arguments. */
    const turns = new Map<string, number>()
    /** A run's tools kept past `finish` for its `agentEnd` (delivered after it), when subscribed. */
    const ending = new Map<string, { offered: Map<string, PiTool>; model?: string; finishedAt: number }>()
    /**
     * Forget runs whose `agentEnd` has not come within OBSERVER_DRAIN_MS of their `finish`: an
     * observer the bridge switched off, a delivery that failed, or one held up longer by later
     * extensions' `finish` (yoagent allows each up to 5 s). Presumed lost, logged: it must neither
     * leak nor hold up unloading.
     */
    const forgetStranded = () => {
      const now = Date.now()
      const forgotten: string[] = []
      for (const [runId, entry] of ending) {
        if (now - entry.finishedAt >= OBSERVER_DRAIN_MS) {
          ending.delete(runId)
          forgotten.push(runId)
        }
      }
      if (forgotten.length === 0) return
      report('info', `[pi] no agent_end within ${OBSERVER_DRAIN_MS / 1000} s of the finish of run(s) ${forgotten.join(', ')}; not waiting for it`)
      if (ending.size === 0) endingSettled?.()
    }
    const running = new Map<string, { toolName: string; args: unknown }>()
    const observerFailed = new Set<string>()
    /** A yoagent tool call as pi names it: a pi tool keeps its name, a built-in gets pi's name and argument shape. */
    const piCall = (runId: string, tool: string, args: unknown) => {
      const own = (snapshots.get(runId) ?? ending.get(runId))?.offered.has(tool) ?? false
      const shape = own ? undefined : ARGS.get(tool)
      let input = args
      try {
        input = shape && args && typeof args === 'object' ? shape.toPi(args as Args) : args
      } catch (error) {
        // An argument shape that cannot take pi's form: shown in yoagent's.
        report('debug', `[pi] ${tool}: arguments shown in yoagent's form to observers: ${message(error)}`)
      }
      return { toolName: own ? tool : (names.get(tool) ?? tool), args: input }
    }
    /** A message as pi's observers see it: its tool calls and results under pi's names and shapes. */
    const observedMessage = (runId: string, message: Message) => {
      const out = piMessage(message) as Record<string, unknown> & { role: string; content?: unknown }
      if (out.role === 'assistant' && Array.isArray(out.content)) {
        out.content = out.content.map((block: Record<string, unknown>) => {
          if (block?.type !== 'toolCall' || typeof block.name !== 'string') return block
          const call = piCall(runId, block.name, block.arguments)
          return { ...block, name: call.toolName, arguments: call.args }
        })
      }
      if (out.role === 'toolResult' && typeof out.toolName === 'string') {
        out.toolName = piCall(runId, out.toolName, undefined).toolName
      }
      return out
    }
    const llm = (runId: string, messages: unknown) =>
      ((messages as Message[] | undefined) ?? [])
        .filter((m) => m && m.role !== ('extension' as never))
        .map((m) => observedMessage(runId, m))
    /** The pi event for a yoagent one, or nothing (the types a subscribed observer does not use). */
    const piEvent = (event: Record<string, unknown> & { type: string; run: RunInfo }): Record<string, unknown> | undefined => {
      const runId = event.run.run_id
      switch (event.type) {
        case 'agentStart':
          turns.set(runId, 0)
          return { type: 'agent_start' }
        case 'agentEnd': {
          turns.delete(runId)
          for (const key of running.keys()) if (key.startsWith(`${runId}/`)) running.delete(key)
          const messages = llm(runId, event.messages)
          ending.delete(runId)
          return { type: 'agent_end', messages }
        }
        case 'turnStart':
          return { type: 'turn_start', turnIndex: turns.get(runId) ?? 0, timestamp: Date.now() }
        case 'turnEnd': {
          const turnIndex = turns.get(runId) ?? 0
          turns.set(runId, turnIndex + 1)
          const message = event.message as Message
          // As pi: only a turn that ended with an assistant message (not a stop or cancel marker).
          if (message?.role !== 'assistant') return undefined
          const stop = (message as { stopReason?: string }).stopReason
          const toolResults = llm(runId, event.toolResults)
          return {
            type: 'turn_end',
            turnIndex,
            message: observedMessage(runId, message),
            toolResults,
            // No session entries in yoagent: ids for this run and turn, and an empty boundary.
            messageEntryId: `${runId}/turn-${turnIndex}`,
            toolResultEntryIds: toolResults.map((_, i) => `${runId}/turn-${turnIndex}/result-${i}`),
            entries: [],
            continue: false,
            context: { contextEntries: [], contextMessages: [], llmMessages: [], pendingMessages: [], canContinue: false },
            outcome: stop === 'aborted' ? 'aborted' : stop === 'error' ? 'error' : 'completed',
          }
        }
        case 'messageStart':
          return { type: 'message_start', message: observedMessage(runId, event.message as Message) }
        case 'messageUpdate': {
          const message = observedMessage(runId, event.message as Message) as { content?: unknown[] }
          const delta = event.delta as { type: string; delta: string }
          return {
            type: 'message_update',
            message,
            assistantMessageEvent: {
              type: DELTA_TYPES[delta.type] ?? `${delta.type}_delta`,
              contentIndex: Math.max(0, (message.content?.length ?? 1) - 1),
              delta: delta.delta,
              partial: message,
            },
          }
        }
        case 'toolExecutionStart': {
          const call = piCall(runId, event.toolName as string, event.args)
          running.set(`${runId}/${event.toolCallId}`, call)
          return { type: 'tool_execution_start', toolCallId: event.toolCallId, ...call }
        }
        case 'toolExecutionUpdate': {
          const call = running.get(`${runId}/${event.toolCallId}`) ?? piCall(runId, event.toolName as string, undefined)
          return { type: 'tool_execution_update', toolCallId: event.toolCallId, ...call, partialResult: event.partialResult }
        }
        case 'toolExecutionEnd': {
          const key = `${runId}/${event.toolCallId}`
          const call = running.get(key) ?? piCall(runId, event.toolName as string, undefined)
          running.delete(key)
          return {
            type: 'tool_execution_end',
            toolCallId: event.toolCallId,
            toolName: call.toolName,
            result: event.result,
            isError: event.isError,
          }
        }
        default:
          return undefined
      }
    }
    /**
     * Fires a yoagent event's pi counterpart at its handlers. The pi event is built now (the
     * run's tools are still known), the handlers run later on one ordered chain: `on_event`
     * returns at once, so a slow observer (a tracer flushing over the network) never meets the
     * bridge's per-event timeout, which would switch every observer off for the run (and fail a
     * required bridge's run). At most MAX_OBSERVER_BACKLOG events wait; past that, events are
     * dropped, reported once. Never throws: a throwing handler is reported once (per extension
     * and event) and the others still run; a result is ignored (a `turn_end` asking to continue
     * or add entries is reported once).
     */
    let chain: Promise<void> = Promise.resolve()
    let backlog = 0
    let dropped = 0
    let closed = false
    /** Unloading has begun: only a finished run's `agent_end` is still taken (see drainObservers). */
    let closing = false
    /** Events not taken while unloading, by type (reported when the drain ends). */
    const droppedWhileClosing = new Map<string, number>()
    /** Wakes drainObservers once every finished run's `agentEnd` has arrived. */
    let endingSettled: (() => void) | undefined
    const mappingFailed = new Set<string>()
    /** Once per run, extension and kind of trouble: a failure in a later run is reported again. */
    const once = (key: string, level: 'warn' | 'info', text: string) => {
      if (observerFailed.has(key)) return
      observerFailed.add(key)
      report(level, text)
    }
    const runHandlers = async (pi: Record<string, unknown>, runId: string, model: string | undefined) => {
      for (const { ext, fn } of handlers(pi.type as string)) {
        let timer: ReturnType<typeof setTimeout> | undefined
        try {
          const call = Promise.resolve().then(() => fn(structuredClone(pi), context(ext.path, undefined, runId, '', model)))
          const budget = new Promise<'late'>((resolve) => {
            timer = setTimeout(() => resolve('late'), OBSERVER_HANDLER_BUDGET_MS)
          })
          const result = (await Promise.race([call, budget])) as
            | 'late'
            | { continue?: unknown; entries?: unknown[] }
            | undefined
          if (result === 'late') {
            // Left running; the queue moves on so one stuck handler cannot stall every observer.
            call.catch((error) =>
              report('debug', `[pi] ${short(ext.path)}: a late ${pi.type} handler failed: ${message(error)}`),
            )
            once(
              `${runId}\0${ext.path}\0${pi.type}\0late`,
              'warn',
              `[pi] ${short(ext.path)}: a ${pi.type} handler did not finish within ${OBSERVER_HANDLER_BUDGET_MS / 1000} s; ` +
                `the observers went on without it (reported once per run)`,
            )
          } else if (pi.type === 'turn_end' && result && (result.continue || (result.entries?.length ?? 0) > 0)) {
            once(
              `${ext.path}\0turn_end-result`,
              'warn',
              `[pi] ${short(ext.path)}: a turn_end result (continue / entries) is not applied in yoagent; ignored`,
            )
          }
        } catch (error) {
          once(
            `${runId}\0${ext.path}\0${pi.type}`,
            'warn',
            `[pi] ${short(ext.path)}: a ${pi.type} handler threw (reported once per run): ${message(error)}`,
          )
        } finally {
          clearTimeout(timer)
        }
      }
      // The run is over for its observers: its once-per-run keys can go.
      if (pi.type === 'agent_end') {
        for (const key of observerFailed) if (key.startsWith(`${runId}\0`)) observerFailed.delete(key)
      }
    }
    /**
     * Fires a yoagent event's pi counterpart at its handlers. The pi event is built now (the
     * run's tools are still known), the handlers run later on one ordered chain: `on_event`
     * returns at once, so a slow observer (a tracer flushing over the network) never meets the
     * bridge's per-event timeout, which would switch every observer off for the run (and fail a
     * required bridge's run). A handler gets OBSERVER_HANDLER_BUDGET_MS before the queue moves
     * on. Past MAX_OBSERVER_BACKLOG waiting events streaming events are dropped (lifecycle ones
     * past twice that), counted and reported when the queue catches up. Never throws: a
     * throwing handler is reported once per run and the others still run; a result is ignored
     * (a `turn_end` asking to continue or add entries is reported once).
     */
    const observe = async (event: Record<string, unknown> & { type: string; run: RunInfo }) => {
      if (refusal || closed) {
        // A run whose `finish` crossed the unload: its end came after the drain. Rare; said.
        if (closed && !refusal && event.type === 'agentEnd') {
          report('info', `[pi] agent_end of run ${event.run.run_id} came after unloading; not delivered to observers`)
        }
        ending.clear()
        endingSettled?.()
        return
      }
      // Unloading: a run whose `finish` came before unloading began still gets its `agent_end`
      // (the bridge delivers `agentEnd` after `finish`, so it can arrive after unloading began);
      // nothing else is taken (counted, reported when the drain ends).
      const lastOfRun = event.type === 'agentEnd' && ending.has(event.run.run_id)
      if (closing && !lastOfRun) {
        droppedWhileClosing.set(event.type, (droppedWhileClosing.get(event.type) ?? 0) + 1)
        return
      }
      // The run's model now, not when the handler runs: by then the run may have ended
      // (`agentEnd` always comes after `finish`) and another run made the latest request.
      const model = runModels.get(event.run.run_id) ?? ending.get(event.run.run_id)?.model ?? latestModel
      let pi: Record<string, unknown> | undefined
      try {
        pi = piEvent(event)
      } catch (error) {
        if (!mappingFailed.has(event.type)) {
          mappingFailed.add(event.type)
          report('warn', `[pi] could not map ${event.type} events for pi observers (reported once): ${message(error)}`)
        }
        return
      } finally {
        if (lastOfRun) {
          ending.delete(event.run.run_id)
          if (ending.size === 0) endingSettled?.()
        }
      }
      if (!pi) return
      const limit = STREAMING_EVENTS.has(pi.type as string) ? MAX_OBSERVER_BACKLOG : 2 * MAX_OBSERVER_BACKLOG
      if (backlog >= limit) {
        if (dropped++ === 0) {
          report('warn', `[pi] observers are ${backlog} events behind; dropping events until they catch up`)
        }
        return
      }
      backlog++
      const next = pi
      const runId = event.run.run_id
      chain = chain
        .then(() => runHandlers(next, runId, model))
        .catch((error) => report('warn', `[pi] observer queue: ${message(error)}`))
        .finally(() => {
          backlog--
          if (backlog === 0 && dropped > 0) {
            report('warn', `[pi] observers caught up; ${dropped} events were dropped`)
            dropped = 0
          }
        })
    }
    drainObservers = async () => {
      closing = true
      // Only runs that finished just now: an older one's `agent_end` is presumed lost.
      forgetStranded()
      let timer: ReturnType<typeof setTimeout> | undefined
      const done = await Promise.race([
        (async () => {
          // First every finished run's `agent_end` (still on its way from the bridge), then the
          // chain it joins.
          if (ending.size > 0) await new Promise<void>((resolve) => (endingSettled = resolve))
          await chain
          return true
        })(),
        new Promise<false>((resolve) => {
          timer = setTimeout(() => resolve(false), OBSERVER_DRAIN_MS)
        }),
      ])
      clearTimeout(timer)
      closed = true
      if (!done) {
        const why = [
          ...(ending.size > 0
            ? [`no agent_end within ${OBSERVER_DRAIN_MS / 1000} s for run(s) ${[...ending.keys()].join(', ')} (dropped if it comes later)`]
            : []),
          ...(backlog > 0 ? [`${backlog} observer event(s) still queued`] : []),
          ...(dropped > 0 ? [`${dropped} event(s) dropped while the observers were behind`] : []),
        ]
        report('warn', `[pi] unloading before the observers were done: ${why.join('; ') || 'timed out'}`)
      }
      // Events of runs still going when unloading began: expected, so not a warning; an
      // `agentEnd` among them is a run whose end came too late to be waited for.
      if (droppedWhileClosing.size > 0) {
        const counts = [...droppedWhileClosing].map(([type, n]) => `${n} ${type}`).join(', ')
        report(droppedWhileClosing.has('agentEnd') ? 'info' : 'debug', `[pi] not delivered to observers while unloading: ${counts}`)
      }
      ending.clear()
    }

    ctx.effect(
      yoagent.register(config.name ?? 'pi-extensions', {
        async tools(run: RunInfo): Promise<ToolSpec[]> {
          // Registrations made since load: reported now (a run cannot refuse the load).
          checkUnmapped(false)
          checkShadowing(false)
          if (refusal) return []
          const paths = registeredBy()
          const tools = frozen(available())
          snapshots.set(run.run_id, { offered: tools, callable: frozen(callable()), sources: paths })
          return [...tools.values()].map((tool) => ({
            name: tool.name,
            // The extension file that registered it: a host's policy may trust a tool by it.
            source: paths.get(tool.name) ?? null,
            label: tool.label ?? null,
            description: [tool.description ?? '', ...(tool.promptGuidelines ?? []).map((g) => `- ${g}`)]
              .filter(Boolean)
              .join('\n'),
            parameters: tool.parameters,
          }))
        },

        async call_tool(call: ToolCall & Cancellable): Promise<ToolResult> {
          // The definition this run was offered, whatever registered the name since.
          const tool = offeredIn(call.run_id).get(call.tool)
          if (!tool) return { text: `pi tool ${call.tool} is not available`, is_error: true }
          const approved = judged.get(callKey(call))
          judged.delete(callKey(call))
          if (approved === undefined || canon(call.args) !== approved) {
            return {
              text: `not run: the arguments of ${call.tool} changed after pi's policies judged them`,
              is_error: true,
            }
          }
          try {
            const out = await tool.execute(call.call_id, call.args, call.signal, undefined, toolContext(call.signal, call.run_id, call.call_id, 0, sourceIn(call.run_id, call.tool)))
            if (out.isError === true) return { text: text(out.content), details: out.details ?? null, is_error: true }
            return { content: blocks(out.content), details: out.details ?? null }
          } catch (error) {
            return { text: message(error), is_error: true }
          }
        },

        async before_tool(call: ToolCall & Cancellable) {
          // Registrations made during the run: caught before the next call, not the next run.
          checkUnmapped(false)
          checkShadowing(false)
          if (refusal) return { deny: refusal }
          // The message making this call ended: its message_end handlers judge it before any tool runs.
          if (watching) {
            const stopped = await checkEnded(call.run_id, call.messages, call.signal)
            if (stopped) return { deny: stopped }
          }
          const piTools = offeredIn(call.run_id)
          const own = piTools.get(call.tool)
          const counterpart = names.get(call.tool)
          // A yoagent built-in whose pi counterpart an extension overrides: the model must use the override.
          if (!own && counterpart && counterpart !== call.tool && piTools.has(counterpart)) {
            return { deny: `a pi extension replaces this tool with "${counterpart}"; call "${counterpart}" instead` }
          }
          const toolName = own ? call.tool : (counterpart ?? call.tool)
          if (inactive(toolName)) {
            return { deny: `"${toolName}" is not an active tool (a pi extension narrowed them with setActiveTools)` }
          }
          const policies = handlers('tool_call')
          const shape = own ? undefined : ARGS.get(call.tool)
          let input: Args
          let base: Args = call.args
          if (own) {
            // As pi's agent loop: prepare, validate, then the policies judge the validated arguments.
            try {
              // On a copy: pi's own prepareArguments (edit's) mutates its argument in place.
              const copy = structuredClone(call.args)
              const prepared = own.prepareArguments ? (own.prepareArguments(copy) as Args) : copy
              input = validateToolArguments(own as never, { name: own.name, arguments: prepared } as never) as Args
            } catch (error) {
              return { deny: message(error) }
            }
          } else {
            // A built-in's relative path is resolved where the extensions look (`ctx.cwd`), so the
            // tool acts there. Only yoagent's own tools: an MCP tool's `path` may be a repository's.
            const builtin = YOAGENT_KEYS.has(call.tool)
            if (builtin && policies.length > 0 && typeof base.path === 'string' && !isAbsolute(base.path)) {
              base = { ...base, path: resolve(cwd, base.path) }
            }
            input = structuredClone(shape ? shape.toPi(base) : base)
          }
          const before = canon(input)
          for (const { ext, fn } of policies) {
            const event = { type: 'tool_call', toolCallId: call.call_id, toolName, input }
            let result: { block?: boolean; reason?: string; terminate?: boolean } | undefined
            try {
              result = (await fn(event, context(ext.path, call.signal, call.run_id))) as typeof result
            } catch (error) {
              // As in pi: a failing tool_call handler blocks the call.
              return { deny: `pi extension ${short(ext.path)} failed: ${message(error)}` }
            }
            if (result?.block) {
              const reason = result.reason ?? `blocked by pi extension ${short(ext.path)}`
              if (result.terminate === true) terminated.set(call.run_id, reason)
              return { deny: reason }
            }
          }
          if (own) {
            judged.set(callKey(call), canon(input))
            // Prepared or coerced arguments count as a rewrite too.
            return canon(input) === canon(call.args) ? undefined : { args: input }
          }
          if (canon(input) === before && base === call.args) return
          let out: Args
          try {
            out = shape ? shape.fromPi(input) : input
          } catch (error) {
            return { deny: message(error) }
          }
          const keys = YOAGENT_KEYS.get(call.tool)
          if (keys) {
            for (const [key, value] of Object.entries(out)) {
              if (!keys.has(key) && canon(value) !== canon(base[key])) {
                return { deny: `a pi extension set "${key}", which yoagent's ${call.tool} does not have` }
              }
            }
          }
          return { args: out }
        },

        async after_tool(call: ToolCall & Cancellable, output: ToolOutput) {
          if (refusal) throw new Error(refusal)
          const editors = handlers('tool_result')
          if (editors.length === 0) return
          const own = offeredIn(call.run_id).has(call.tool)
          const shape = own ? undefined : ARGS.get(call.tool)
          const event = {
            type: 'tool_result',
            toolCallId: call.call_id,
            toolName: own ? call.tool : (names.get(call.tool) ?? call.tool),
            input: shape ? shape.toPi(call.args) : call.args,
            // yoagent's text and image blocks have pi's shape.
            content: output.content as Block[],
            details: output.details,
            isError: output.is_error,
          }
          const changed = { content: false, details: false, isError: false }
          const failed: string[] = []
          for (const { ext, fn } of editors) {
            try {
              const result = (await fn(event, context(ext.path, call.signal, call.run_id))) as
                | { content?: Block[]; details?: unknown; isError?: boolean }
                | undefined
              if (result?.content !== undefined) {
                event.content = result.content
                changed.content = true
              }
              if (result?.details !== undefined) {
                event.details = result.details
                changed.details = true
              }
              if (result?.isError !== undefined) {
                event.isError = result.isError
                changed.isError = true
              }
            } catch (error) {
              failed.push(`${short(ext.path)}: ${message(error)}`)
            }
          }
          if (failed.length > 0) {
            // Unlike pi (which skips it): a redaction that failed must not let the raw output through.
            throw new Error(`pi tool_result handlers failed, the result is withheld: ${failed.join('; ')}`)
          }
          if (!changed.content && !changed.details && !changed.isError) return
          return {
            // Only a replaced content is sent back, as blocks (images kept): yoagent's edit replaces every block.
            ...(changed.content ? { content: blocks(event.content) } : {}),
            ...(changed.details ? { details: event.details ?? null } : {}),
            ...(changed.isError ? { is_error: event.isError } : {}),
          }
        },

        async on_input(input) {
          if (refusal) return { reject: refusal }
          for (const { ext, fn } of handlers('input')) {
            const event = { type: 'input', text: input.text, source: 'interactive' }
            let result: { action?: string } | undefined
            try {
              result = (await fn(event, context(ext.path, input.signal, input.run_id))) as typeof result
            } catch (error) {
              // Unlike pi (which goes on): an input check that failed rejects.
              return { reject: `pi extension ${short(ext.path)} failed: ${message(error)}` }
            }
            if (result?.action === 'handled') return { reject: `handled by pi extension ${short(ext.path)}` }
            if (result?.action === 'transform') {
              return { reject: `pi extension ${short(ext.path)} would rewrite the prompt, which yoagent cannot do` }
            }
          }
        },

        async before_model(turn) {
          if (typeof turn.model === 'string' && turn.model) {
            runModels.set(turn.run_id, turn.model)
            latestModel = turn.model
          }
          checkUnmapped(false)
          checkShadowing(false)
          if (refusal) return { stop: refusal }
          const stop = terminated.get(turn.run_id)
          if (stop) return { stop }
          if (watching) {
            // Prompts and tool results ended since; then the context this request sends.
            const stopped =
              (await checkEnded(turn.run_id, turn.messages, turn.signal)) ?? (await checkContext(turn.run_id, turn.messages, turn.signal))
            if (stopped) return { stop: stopped }
          }
          if (handlers('before_agent_start').length === 0) return
          let note = notes.get(turn.run_id)
          if (!note) {
            note = startNote(turn.latest_user_text ?? '', turn.signal, turn.run_id)
            notes.set(turn.run_id, note)
          }
          const added = await note
          return added ? { note: added } : undefined
        },

        // Only with message_end / context handlers: the answer's message_end check.
        ...(watching
          ? {
              async on_stop(stop: Stop & Cancellable) {
                const stopped = await checkEnded(stop.run_id, stop.messages, stop.signal)
                // The answer was already given and stands. `{fail}` fails the run only when the host
                // made the bridge required (otherwise yoagent logs it); later runs are refused either way.
                if (stopped) return { fail: stopped }
              },
            }
          : {}),

        async finish(outcome) {
          notes.delete(outcome.run_id)
          terminated.delete(outcome.run_id)
          ended.delete(outcome.run_id)
          queue.delete(outcome.run_id)
          for (const key of judged.keys()) if (key.startsWith(`${outcome.run_id}/`)) judged.delete(key)
          // `agentEnd` comes after `finish`: it names tools from what this run offered.
          const snapshot = snapshots.get(outcome.run_id)
          forgetStranded()
          // Not once unloading began: the drain may already be past waiting, and the bridge may
          // not send this run's `agentEnd` at all (its `finish` raced the unload).
          if (snapshot && subscribed.has('agentEnd') && !closing && !closed) {
            ending.set(outcome.run_id, { ...snapshot, model: runModels.get(outcome.run_id), finishedAt: Date.now() })
          }
          snapshots.delete(outcome.run_id)
          runModels.delete(outcome.run_id)
          // Observer bookkeeping: whatever event types are subscribed (the bridge delivers the
          // run's events before `finish`; only `agentEnd`, which needs neither, comes after).
          turns.delete(outcome.run_id)
          for (const key of running.keys()) if (key.startsWith(`${outcome.run_id}/`)) running.delete(key)
        },
        // Only with observer handlers at load: pi's observer events, from yoagent's.
        ...(subscribed.size > 0 ? { on_event: observe } : {}),
      }, {
        ...(watching ? { messages: true } : {}),
        ...(subscribed.size > 0 ? { events: [...subscribed] } : {}),
      }),
    )
  },
})

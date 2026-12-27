// Types for yoagent-plugin.mjs. Hook parameters and answers are the
// protocol's own JSON (PROTOCOL.md): they are typed loosely here, with the
// members a hook most often reads.

export const PROTOCOL: 1;

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

/** A text or image block of tool output. */
export type ContentBlock =
  | { type: "text"; text: string }
  | { type: "image"; data: string; mimeType: string }
  | { type: string; [key: string]: unknown };

/** The host, as a hook or tool sees it while it answers a request. */
export interface Host {
  /** The host functions this plugin was granted. */
  readonly functions: string[];
  /** Call one; resolves to its result, or throws what the host answered (`error.code`). */
  call(name: string, args?: Record<string, unknown>, options?: { source?: string }): Promise<Record<string, any>>;
}

export interface HookContext {
  /** Aborts when the host gives up on the request. */
  signal: AbortSignal;
  host: Host;
}

export interface ToolContext extends HookContext {
  runId?: string;
  callId?: string;
}

export type ToolResult = string | null | undefined | { content?: ContentBlock[]; details?: unknown; is_error?: boolean };

export interface Tool {
  name: string;
  description?: string;
  /** A JSON Schema for the arguments. Left out: an object with no properties. */
  parameters?: Record<string, unknown>;
  /** What inside the plugin offers this tool, when it bundles several. */
  source?: string;
  execute(args: any, ctx: ToolContext): ToolResult | Promise<ToolResult>;
}

/** A hook's answer. A decision must be said: answering nothing is not one, and the host then refuses. */
type Answer<T> = T | Promise<T>;

export interface Hooks {
  input?(params: { text: string; [key: string]: any }, ctx: HookContext): Answer<{ decision: "pass" } | { decision: "reject"; reason?: string }>;
  beforeModel?(
    params: { model: string; [key: string]: any },
    ctx: HookContext,
  ): Answer<{ decision: "continue" } | { decision: "note"; text: string } | { decision: "stop" | "fail"; reason?: string }>;
  beforeTool?(
    params: { call: { id: string; name: string; arguments: any }; [key: string]: any },
    ctx: HookContext,
  ): Answer<{ decision: "allow" } | { decision: "deny"; reason?: string } | { decision: "modify"; arguments: unknown }>;
  afterTool?(
    params: { call: { id: string; name: string; arguments: any }; output: { content: ContentBlock[]; is_error: boolean; details?: unknown }; [key: string]: any },
    ctx: HookContext,
    // Answering nothing keeps the output as it is.
  ): Answer<{ content?: ContentBlock[]; is_error?: boolean; details?: unknown } | void>;
  stop?(
    params: { answer: string; continues: number; [key: string]: any },
    ctx: HookContext,
  ): Answer<{ decision: "accept" } | { decision: "continue"; text: string } | { decision: "fail"; reason?: string }>;
  /** Observes an event; answers nothing. */
  event?(params: { run_id: string; event: { type: string; [key: string]: any }; [key: string]: any }): void | Promise<void>;
}

export interface PluginDefinition {
  name: string;
  version?: string;
  tools?: Tool[];
  hooks?: Hooks;
  /** Declare it when `afterTool` redacts: the host then withholds output this plugin could not check. */
  filtersToolOutput?: boolean;
  /** Ask to judge a call again after another extension rewrote it. */
  rechecksModifiedCalls?: boolean;
  /** Ask for the conversation's messages in hook parameters. */
  messages?: boolean;
  /** The event types to receive (all, when left out). */
  events?: string[];
  /** Sees what the host said when it started the plugin. Throw to refuse to start. */
  onInitialize?(params: Record<string, any>): void | Promise<void>;
  /** Called when a run starts; may return tools for that run alone. */
  onRunStart?(params: Record<string, any>): void | { tools?: Tool[] } | Promise<void | { tools?: Tool[] }>;
  onRunEnd?(params: Record<string, any>): void | Promise<void>;
}

/** One protocol message. */
export type Message = Record<string, any>;

export interface ObjectPlugin {
  /** One message in; its reply out (nothing, for a notification). Never throws. */
  send(message: Message, host?: { send(message: Message): Promise<Message> }): Promise<Message | undefined>;
}

/** A plugin as an object (the protocol's "Object" carrier). */
export function createPlugin(definition: PluginDefinition, options?: { toHost?: (message: Message) => void }): ObjectPlugin;

/** Run this process as a plugin, over standard input and output. */
export function definePlugin(definition: PluginDefinition): void;

/** A plugin at a URL: a web `fetch` handler (the protocol's "HTTP" carrier). */
export function httpPlugin(definition: PluginDefinition): (request: Request) => Promise<Response>;

/** Log: through the host in a child process, else to standard error or the console. */
export function log(message: unknown, level?: "error" | "warn" | "info" | "debug", about?: { runId?: string; source?: string }): void;

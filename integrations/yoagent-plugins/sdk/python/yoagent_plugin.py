"""yoagent plugin SDK for Python: the protocol in PROTOCOL.md, over the
child-process carrier.

    from yoagent_plugin import Plugin
    plugin = Plugin("policy")

    @plugin.hook("before_tool")
    def judge(params, ctx):
        return {"decision": "allow"}

    @plugin.tool("shout", "Upper-case a text", {"type": "object", "properties": {}})
    def shout(arguments, ctx):
        return arguments["text"].upper()

    plugin.run()

Hook parameters and answers are the protocol's own JSON. Each request runs
on its own thread, so hooks and tools may overlap: guard state they share.
`ctx.cancelled` is a `threading.Event` set when the host gives up on the
request.

Standard output is the protocol's: log with `plugin.log(...)` or to standard
error, never with print.
"""

import json
import os
import sys
import threading

PROTOCOL = 1
HOOKS = ("input", "before_model", "before_tool", "after_tool", "stop", "event")


class ProtocolError(Exception):
    """An error with a protocol code; any other exception is answered -32000."""

    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


class Context:
    """What a hook or tool is told about its request."""

    def __init__(self, run_id=None, call_id=None):
        self.run_id = run_id
        self.call_id = call_id
        self.cancelled = threading.Event()


def _describe(tool):
    described = {k: tool.get(k) for k in ("name", "description", "parameters", "source")}
    if described["parameters"] is None:
        described["parameters"] = {"type": "object", "properties": {}}
    return {k: v for k, v in described.items() if v is not None}


class Plugin:
    def __init__(
        self,
        name,
        version=None,
        filters_tool_output=False,
        rechecks_modified_calls=False,
        messages=False,
        events=None,
    ):
        self.name = name
        self.version = version
        self.flags = {
            "filters_tool_output": filters_tool_output,
            "rechecks_modified_calls": rechecks_modified_calls,
            "messages": messages,
        }
        self.events = events
        self.hooks = {}
        self.tools = {}
        self.initialize = None
        self.run_start = None
        self.run_end = None
        self._run_tools = {}
        self._running = {}
        self._lock = threading.Lock()
        self._out = threading.Lock()

    def hook(self, name):
        """Register `function(params, ctx)` as the hook `name`. The `event`
        hook gets `function(params)` and answers nothing."""
        if name not in HOOKS:
            raise ValueError(f"no hook named {name}")

        def register(function):
            self.hooks[name] = function
            return function

        return register

    def tool(self, name, description, parameters=None, source=None):
        """Register `function(arguments, ctx)` as a tool. It returns a string,
        or `{"content": [...], "details": ..., "is_error": ...}`."""

        def register(function):
            self.tools[name] = {
                "name": name,
                "description": description,
                "parameters": parameters,
                "source": source,
                "execute": function,
            }
            return function

        return register

    def on_initialize(self, function):
        """Register `function(params)`, which sees what the host said when
        it started the plugin (`host`, `tools_only`). Raise to refuse to
        start."""
        self.initialize = function
        return function

    def on_run_start(self, function):
        """Register `function(params)`, called when a run starts. It may
        return `{"tools": [...]}` (dicts like the ones `tool` builds, with
        `execute`) to offer that run its own tools."""
        self.run_start = function
        return function

    def on_run_end(self, function):
        """Register `function(params)`, called when a run ended."""
        self.run_end = function
        return function

    def _send(self, message):
        # `allow_nan=False`: NaN is not JSON, and the host would skip the line.
        line = json.dumps({"jsonrpc": "2.0", **message}, allow_nan=False) + "\n"
        with self._out:
            sys.stdout.write(line)
            sys.stdout.flush()

    def log(self, message, level="info", run_id=None, source=None):
        params = {"level": level, "message": str(message), "run_id": run_id, "source": source}
        self._send({"method": "log", "params": params})

    def _declared(self):
        hooks = [name for name in HOOKS if name in self.hooks]
        if self.run_start or self.run_end:
            hooks.insert(0, "run")
        return hooks

    def _handle(self, method, params, ctx):
        if method == "initialize":
            protocol = params.get("protocol")
            if type(protocol) is not int or protocol < PROTOCOL:
                raise RuntimeError(f"the host speaks protocol {protocol}, this plugin {PROTOCOL}")
            if self.initialize:
                self.initialize(params)
            answer = {
                "protocol": PROTOCOL,
                "name": self.name,
                "hooks": self._declared(),
                "tools": [_describe(tool) for tool in self.tools.values()],
                **self.flags,
            }
            if self.version is not None:
                answer["version"] = self.version
            if self.events is not None:
                answer["events"] = list(self.events)
            return answer
        if method == "run/start":
            started = (self.run_start(params) if self.run_start else None) or {}
            tools = started.get("tools")
            # An empty list is an answer: this run gets no tools.
            if tools is None:
                return {}
            with self._lock:
                self._run_tools[params.get("run_id")] = {tool["name"]: tool for tool in tools}
            return {"tools": [_describe(tool) for tool in tools]}
        if method == "run/end":
            with self._lock:
                self._run_tools.pop(params.get("run_id"), None)
            if self.run_end:
                self.run_end(params)
            return {}
        if method == "tool/call":
            call = params.get("call")
            if not isinstance(call, dict) or "name" not in call:
                raise ProtocolError(-32602, "no `call`")
            with self._lock:
                tools = self._run_tools.get(params.get("run_id"), self.tools)
            tool = tools.get(call["name"])
            if tool is None:
                raise ProtocolError(-32602, f"no tool named {call['name']}")
            ctx.call_id = call.get("id")
            result = tool["execute"](call.get("arguments"), ctx)
            if isinstance(result, str):
                return {"content": [{"type": "text", "text": result}]}
            if result is None:
                return {"content": []}
            if not isinstance(result, dict):
                raise RuntimeError("a tool returns a string or a dict with `content`")
            return {"content": [], **result}
        hook = None if method == "event" else self.hooks.get(method)
        if hook is None:
            raise ProtocolError(-32601, f"unknown method {method}")
        # Only "nothing" stands for `{}`: any other wrong answer (a list, a
        # number) goes out as it is, and the host refuses it. Turning it
        # into `{}` would tell the host "keep the output" for a filter.
        result = hook(params, ctx)
        return {} if result is None else result

    def _answer(self, request_id, method, params, ctx):
        try:
            self._send({"id": request_id, "result": self._handle(method, params, ctx)})
        except ProtocolError as error:
            self._send({"id": request_id, "error": {"code": error.code, "message": str(error)}})
        except Exception as error:  # the host gets the message, not a dead process
            self._send({"id": request_id, "error": {"code": -32000, "message": str(error)}})
        except BaseException as error:  # `sys.exit()` in a handler ends its thread only
            message = f"the handler ended with {type(error).__name__}"
            self._send({"id": request_id, "error": {"code": -32000, "message": message}})
        finally:
            with self._lock:
                self._running.pop(request_id, None)

    def _notified(self, method, params):
        if method == "cancel":
            cancelled = params.get("id")
            if type(cancelled) not in (int, str):
                return
            with self._lock:
                ctx = self._running.get(cancelled)
            if ctx is not None:
                ctx.cancelled.set()
        elif method == "event" and "event" in self.hooks:
            try:
                self.hooks["event"](params)
            except Exception as error:
                self.log(f"event: {error}", "warn")

    def run(self):
        """Serve requests until the host closes this process's input."""
        # Bytes, split at "\n" only and decoded as UTF-8 whatever the locale:
        # text mode would follow the locale and stop at a byte it cannot read.
        for raw in sys.stdin.buffer:
            try:
                message = json.loads(raw.decode("utf-8", errors="replace"))
            except ValueError:
                continue
            if not isinstance(message, dict):
                continue
            method = message.get("method")
            request_id = message.get("id")
            is_request = type(request_id) in (int, str)
            if not isinstance(method, str):
                # With a `result` or an `error` it is a reply (to a request
                # of this plugin's own), not a broken request.
                if is_request and "result" not in message and "error" not in message:
                    error = {"code": -32600, "message": "a request has a method"}
                    self._send({"id": request_id, "error": error})
                continue
            params = message.get("params")
            if not isinstance(params, dict):
                params = {}
            if not is_request:
                # A notification: handled in order, here, and never answered.
                self._notified(method, params)
                continue
            ctx = Context(run_id=params.get("run_id"))
            with self._lock:
                self._running[request_id] = ctx
            threading.Thread(
                target=self._answer, args=(request_id, method, params, ctx), daemon=True
            ).start()
        # The host closed our input: it is gone, or done with us. Requests
        # still running are not waited for.
        sys.stdout.flush()
        os._exit(0)

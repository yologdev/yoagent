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
request. `ctx.host.call(name, arguments)` calls a host function this plugin
was granted (`ctx.host.functions` lists them) and returns its result, or
raises `HostCallError` with what the host answered.

Standard output is the protocol's: log with `plugin.log(...)` or to standard
error, never with print.

`plugin.serve_http(port=8787)` serves the same plugin at a URL instead (the
protocol's HTTP carrier); logs then go to standard error.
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


class HostCallError(Exception):
    """A host function did not answer with a result. `code` is the host's
    error code."""

    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


class Host:
    """The host, as a hook or tool sees it while it answers a request."""

    def __init__(self, plugin, during, run_id):
        self._plugin = plugin
        self._during = during
        self._run_id = run_id

    @property
    def functions(self):
        """The host functions this plugin was granted."""
        return list(self._plugin._granted)

    def call(self, name, arguments=None, source=None):
        """Call the host function `name` and wait for its result (a dict)."""
        return self._plugin._call_host(name, arguments or {}, self._during, self._run_id, source)


class Context:
    """What a hook or tool is told about its request."""

    def __init__(self, run_id=None, call_id=None, host=None):
        self.run_id = run_id
        self.call_id = call_id
        self.cancelled = threading.Event()
        self.host = host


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
        self._granted = []
        self._host_calls = {}
        self._host_call_count = 0
        self._lock = threading.Lock()
        self._out = threading.Lock()
        # Over HTTP: request id -> where the messages of that request go
        # (its response). `None` on standard output.
        self._sinks = None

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

    def _send(self, message, during=None):
        """Send `message`; over HTTP, on the response to the request
        `during`. Whether it went anywhere."""
        message = {"jsonrpc": "2.0", **message}
        # `allow_nan=False`: NaN is not JSON, and the host would skip the line.
        line = json.dumps(message, allow_nan=False) + "\n"
        if self._sinks is None:
            with self._out:
                sys.stdout.write(line)
                sys.stdout.flush()
            return True
        with self._lock:
            sink = self._sinks.get(during)
        if sink is not None:
            sink((message, line))
            return True
        if message.get("method") == "log":
            params = message["params"]
            with self._out:
                sys.stderr.write(f"[{params['level']}] {params['message']}\n")
            return True
        # The request is over: its response takes nothing more.
        return False

    def log(self, message, level="info", run_id=None, source=None):
        params = {"level": level, "message": str(message), "run_id": run_id, "source": source}
        self._send({"method": "log", "params": params})

    def _call_host(self, name, arguments, during, run_id, source):
        answered = threading.Event()
        holder = {}
        with self._lock:
            self._host_call_count += 1
            call_id = f"h{self._host_call_count}"
            self._host_calls[call_id] = (answered, holder)
        params = {"name": name, "arguments": arguments, "during": during}
        if run_id is not None:
            params["run_id"] = run_id
        if source is not None:
            params["source"] = source
        if not self._send({"id": call_id, "method": "host/call", "params": params}, during):
            with self._lock:
                self._host_calls.pop(call_id, None)
            raise HostCallError(-32800, "the request this call belongs to is over")
        if self._sinks is None:
            # The host answers every call, also when it gave up on the
            # request the call belongs to.
            answered.wait()
        else:
            # Over HTTP the answer is a request of the host's own, which a
            # host that hung up never sends: stop waiting when the request
            # this call belongs to was given up on.
            with self._lock:
                ctx = self._running.get(during)
            while not answered.wait(0.05):
                if ctx is None or ctx.cancelled.is_set():
                    with self._lock:
                        self._host_calls.pop(call_id, None)
                    raise HostCallError(-32800, "the host gave up on the request this call belongs to")
        reply = holder["reply"]
        error = reply.get("error")
        if error or not isinstance(reply.get("result"), dict):
            error = error if isinstance(error, dict) else {}
            message = error.get("message", "the host answered nothing usable")
            raise HostCallError(error.get("code", -32603), str(message))
        return reply["result"]

    def _replied(self, message):
        with self._lock:
            waiting = self._host_calls.pop(message.get("id"), None)
        if waiting is not None:
            answered, holder = waiting
            holder["reply"] = message
            answered.set()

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
            granted = params.get("host_functions")
            if isinstance(granted, list):
                self._granted = [name for name in granted if isinstance(name, str)]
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
        def answer(reply):
            self._send({"id": request_id, **reply}, request_id)

        try:
            answer({"result": self._handle(method, params, ctx)})
        except ProtocolError as error:
            answer({"error": {"code": error.code, "message": str(error)}})
        except Exception as error:  # the host gets the message, not a dead process
            answer({"error": {"code": -32000, "message": str(error)}})
        except BaseException as error:  # `sys.exit()` in a handler ends its thread only
            answer({"error": {"code": -32000, "message": f"the handler ended with {type(error).__name__}"}})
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
                # With a `result` or an `error` it is a reply to a request
                # of this plugin's own (a host call), not a broken request.
                if is_request and ("result" in message or "error" in message):
                    self._replied(message)
                elif is_request:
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
            run_id = params.get("run_id")
            ctx = Context(run_id=run_id, host=Host(self, request_id, run_id))
            with self._lock:
                self._running[request_id] = ctx
            threading.Thread(
                target=self._answer, args=(request_id, method, params, ctx), daemon=True
            ).start()
        # The host closed our input: it is gone, or done with us. Requests
        # still running are not waited for.
        sys.stdout.flush()
        os._exit(0)

    def serve_http(self, host="127.0.0.1", port=8787, on_ready=None):
        """Serve this plugin at `http://host:port/` (any path) until the
        process ends: the protocol's HTTP carrier. `port=0` lets the system
        pick one; `on_ready(port)` is called once it listens.

        One plugin object answers every host that connects, so they share
        what it keeps (granted host functions are those of the last
        `initialize`): run one server per host that must not. It listens on
        the loopback address unless told otherwise and checks no
        credentials: put it behind something that does before it is
        reachable from elsewhere."""
        import queue
        import select
        import socket
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

        # The largest message taken.
        max_body = 64 * 1024 * 1024

        plugin = self
        plugin._sinks = {}

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _empty(self, status):
                self.send_response(status)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def do_DELETE(self):
                self._empty(204)

            def do_POST(self):
                try:
                    length = int(self.headers.get("Content-Length") or 0)
                    if not 0 <= length <= max_body:
                        raise ValueError("no usable Content-Length")
                    message = json.loads(self.rfile.read(length).decode("utf-8", errors="replace"))
                except ValueError:
                    return self._empty(400)
                if not isinstance(message, dict):
                    return self._empty(400)
                method = message.get("method")
                request_id = message.get("id")
                is_request = type(request_id) in (int, str)
                if not isinstance(method, str):
                    if is_request and ("result" in message or "error" in message):
                        plugin._replied(message)
                    return self._empty(202)
                params = message.get("params")
                if not isinstance(params, dict):
                    params = {}
                if not is_request:
                    plugin._notified(method, params)
                    return self._empty(202)
                # What the request sends goes out on its response: its own
                # host calls as lines, then the reply.
                lines = queue.Queue()
                run_id = params.get("run_id")
                ctx = Context(run_id=run_id, host=Host(plugin, request_id, run_id))
                with plugin._lock:
                    plugin._running[request_id] = ctx
                    plugin._sinks[request_id] = lines.put
                threading.Thread(
                    target=plugin._answer, args=(request_id, method, params, ctx), daemon=True
                ).start()

                def is_reply(sent):
                    return "method" not in sent and sent.get("id") == request_id

                def hung_up():
                    # A host that gives up closes the connection: it reads
                    # as ended, with nothing more to read.
                    try:
                        readable, _, _ = select.select([self.connection], [], [], 0)
                        return bool(readable) and self.connection.recv(1, socket.MSG_PEEK) == b""
                    except OSError:
                        return True

                def next_line():
                    while True:
                        try:
                            return lines.get(timeout=0.2)
                        except queue.Empty:
                            if hung_up():
                                raise ConnectionError("the host hung up") from None

                try:
                    sent, line = next_line()
                    if is_reply(sent):
                        body = line.encode("utf-8")
                        self.send_response(200)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                        return
                    self.send_response(200)
                    self.send_header("Content-Type", "application/x-ndjson")
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    while True:
                        chunk = line.encode("utf-8")
                        self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
                        self.wfile.flush()
                        if is_reply(sent):
                            break
                        sent, line = next_line()
                    self.wfile.write(b"0\r\n\r\n")
                except OSError:
                    # The host hung up: it gave up on this request. Its
                    # handler is told, and its open host calls end.
                    ctx.cancelled.set()
                    self.close_connection = True
                finally:
                    with plugin._lock:
                        plugin._sinks.pop(request_id, None)

        server = ThreadingHTTPServer((host, port), Handler)
        server.daemon_threads = True
        if on_ready:
            on_ready(server.server_address[1])
        server.serve_forever()

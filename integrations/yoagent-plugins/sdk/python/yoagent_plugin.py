"""yoagent plugin SDK for Python: the protocol in PROTOCOL.md.

    from yoagent_plugin import Plugin
    plugin = Plugin("policy")

    @plugin.hook("before_tool")
    def judge(params):
        return {"decision": "allow"}

    @plugin.tool("shout", "Upper-case a text", {"type": "object", "properties": {}})
    def shout(arguments, ctx):
        return arguments["text"].upper()

    plugin.run()

stdout is the protocol's: log with `plugin.log(...)` or to stderr, never print.
Requests are handled one at a time, in order.
"""

import json
import sys

PROTOCOL = 1
HOOKS = ("input", "before_model", "before_tool", "after_tool", "stop", "event")


class Plugin:
    def __init__(self, name, filters_tool_output=False, rechecks_modified_calls=False, messages=False):
        self.name = name
        self.flags = {
            "filters_tool_output": filters_tool_output,
            "rechecks_modified_calls": rechecks_modified_calls,
            "messages": messages,
        }
        self.hooks = {}
        self.tools = {}

    def hook(self, name):
        if name not in HOOKS:
            raise ValueError(f"no hook named {name}")

        def register(function):
            self.hooks[name] = function
            return function

        return register

    def tool(self, name, description, parameters):
        def register(function):
            self.tools[name] = {
                "name": name,
                "description": description,
                "parameters": parameters,
                "execute": function,
            }
            return function

        return register

    def _send(self, message):
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        sys.stdout.flush()

    def log(self, message, level="info"):
        self._send({"method": "log", "params": {"level": level, "message": str(message)}})

    def _handle(self, method, params):
        if method == "initialize":
            if params.get("protocol") != PROTOCOL:
                raise RuntimeError(f"the host speaks protocol {params.get('protocol')}, this plugin {PROTOCOL}")
            return {
                "protocol": PROTOCOL,
                "name": self.name,
                "hooks": list(self.hooks),
                "tools": [{k: v for k, v in tool.items() if k != "execute"} for tool in self.tools.values()],
                **self.flags,
            }
        if method in ("run/start", "run/end"):
            return {}
        if method == "tool/call":
            call = params["call"]
            tool = self.tools.get(call["name"])
            if tool is None:
                raise RuntimeError(f"no tool named {call['name']}")
            result = tool["execute"](call["arguments"], {"run_id": params.get("run_id"), "call_id": call["id"]})
            if isinstance(result, str):
                return {"content": [{"type": "text", "text": result}]}
            return result or {"content": []}
        hook = self.hooks.get(method)
        if hook is None:
            raise RuntimeError(f"unknown method {method}")
        return hook(params) or {}

    def run(self):
        for line in sys.stdin:
            try:
                message = json.loads(line)
            except ValueError:
                continue
            request_id = message.get("id")
            method = message.get("method")
            params = message.get("params") or {}
            if request_id is None:
                if method == "event" and "event" in self.hooks:
                    self.hooks["event"](params)
                continue
            try:
                self._send({"id": request_id, "result": self._handle(method, params)})
            except Exception as error:  # the host gets the message, not a dead process
                self._send({"id": request_id, "error": {"code": -32000, "message": str(error)}})

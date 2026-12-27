"""The conformance plugin (see ../README.md), written with the Python SDK."""

import json
import os
import sys
import threading
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "sdk", "python"))

from yoagent_plugin import HostCallError, Plugin  # noqa: E402

plugin = Plugin("conformance", version="1.0.0", filters_tool_output=True)
seen = {"events": 0, "runs_started": 0, "runs_ended": 0, "cancelled": 0}
lock = threading.Lock()
NO_PARAMETERS = {"type": "object", "properties": {}}


def count(key):
    with lock:
        seen[key] += 1


@plugin.on_run_start
def run_started(run):
    count("runs_started")
    if run.get("label") == "none":
        return {"tools": []}
    if run.get("label") != "tools":
        return {}
    per_run = {
        "name": "per_run",
        "description": "A tool for this run alone",
        "execute": lambda arguments, ctx: "per run",
    }
    return {"tools": [per_run]}


@plugin.on_run_end
def run_ended(end):
    count("runs_ended")


@plugin.tool(
    "echo",
    "Answer the text it was given",
    {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
)
def echo(arguments, ctx):
    return arguments["text"]


@plugin.tool("fail", "Fail", NO_PARAMETERS)
def fail(arguments, ctx):
    raise RuntimeError("this tool always fails")


@plugin.tool("refuse", "Answer an error the model reads", NO_PARAMETERS)
def refuse(arguments, ctx):
    return {"content": [{"type": "text", "text": "refused"}], "is_error": True}


@plugin.tool("wait", "Wait until the host cancels the call", NO_PARAMETERS)
def wait(arguments, ctx):
    ctx.cancelled.wait()
    count("cancelled")
    return "cancelled"


@plugin.tool(
    "ask_host",
    "Call the host function `echo` and answer what it said",
    {"type": "object", "properties": {"text": {"type": "string"}}},
)
def ask_host(arguments, ctx):
    try:
        return ctx.host.call("echo", {"text": arguments["text"]})["text"]
    except HostCallError as error:
        return {"content": [{"type": "text", "text": f"{error.code}: {error}"}], "is_error": True}


@plugin.tool(
    "seen",
    "What the plugin has counted",
    {
        "type": "object",
        "properties": {
            "wait_for_cancelled": {"type": "integer"},
            "wait_for_events": {"type": "integer"},
        },
    },
)
def seen_so_far(arguments, ctx):
    arguments = arguments or {}
    cancelled = arguments.get("wait_for_cancelled", 0)
    events = arguments.get("wait_for_events", 0)
    while True:
        with lock:
            counts = dict(seen)
        if counts["cancelled"] >= cancelled and counts["events"] >= events:
            break
        time.sleep(0.005)
    return {"content": [{"type": "text", "text": json.dumps(counts)}], "details": counts}


@plugin.hook("input")
def check_input(params, ctx):
    if "reject" in params["text"]:
        return {"decision": "reject", "reason": "rejected"}
    return {"decision": "pass"}


@plugin.hook("before_model")
def before_model(params, ctx):
    return {"decision": "note", "text": f"model:{params['model']}"}


@plugin.hook("before_tool")
def before_tool(params, ctx):
    arguments = params["call"].get("arguments") or {}
    if arguments.get("throw"):
        raise RuntimeError("this call makes the hook fail")
    if arguments.get("deny"):
        return {"decision": "deny", "reason": "denied"}
    if arguments.get("rewrite"):
        return {"decision": "modify", "arguments": {"rewritten": True}}
    return {"decision": "allow"}


@plugin.hook("after_tool")
def after_tool(params, ctx):
    content = params["output"]["content"]

    def has_secret(block):
        return block.get("type") == "text" and "secret" in block.get("text", "")

    if not any(has_secret(block) for block in content):
        return {}
    return {
        "content": [
            {**block, "text": block["text"].replace("secret", "[redacted]")}
            if block.get("type") == "text"
            else block
            for block in content
        ]
    }


@plugin.hook("stop")
def stop(params, ctx):
    if "unfinished" in params["answer"] and params["continues"] == 0:
        return {"decision": "continue", "text": "finish"}
    return {"decision": "accept"}


@plugin.hook("event")
def event(params):
    count("events")


# `--http`: served at a URL (the port is printed), else a child process.
if "--http" in sys.argv:
    plugin.serve_http(port=0, on_ready=lambda port: print(port, flush=True))
else:
    plugin.run()

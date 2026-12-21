"""A Python plugin: a tool, a policy and an output filter."""
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "..", "sdk", "python"))
from yoagent_plugin import Plugin  # noqa: E402

plugin = Plugin("policy-python", filters_tool_output=True)


@plugin.tool("count", "Count the words of a text", {"type": "object", "properties": {"text": {"type": "string"}}})
def count(arguments, ctx):
    return str(len(arguments.get("text", "").split()))


@plugin.hook("before_tool")
def judge(params):
    text = params["call"]["arguments"].get("text", "")
    if "secret" in text:
        return {"decision": "deny", "reason": "it names a secret"}
    return {"decision": "allow"}


@plugin.hook("after_tool")
def redact(params):
    content = [
        {**block, "text": block["text"].replace("password", "[hidden]")} if block.get("type") == "text" else block
        for block in params["output"]["content"]
    ]
    return {"content": content}


plugin.run()

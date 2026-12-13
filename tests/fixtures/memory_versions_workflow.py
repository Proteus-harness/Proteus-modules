"""Exercise ordinary tool admission and context building with no network or model."""
import json
import sys
import uuid

sys.path.insert(0, sys.argv[1])
from component_runtime import ProtocolError, run_component


def initialize(params):
    slot = {"slot": "workflow", "module_id": "memory_versions", "contract_version": "v1"}
    exports = params["exports"]
    if len(exports) != 1 or any(exports[0].get(k) != v for k, v in slot.items()):
        raise ProtocolError("unexpected memory workflow export")
    return {
        "protocol_version": "proteus.component/v1",
        "component_id": params["component_id"],
        "exports": [{**slot, "composition": "select_one", "module_features": [], "config_schema": None}],
    }


def invoke(context, method, params):
    if method != "run":
        raise ProtocolError("expected run")
    task = params["task"]
    if task["text"].startswith("remember "):
        content = task["text"].removeprefix("remember ")
        call = {
            "id": str(uuid.uuid4()),
            "name": "remember_fact",
            "args": {"kind": "fact", "content": content, "metadata": {"fixture": ["π", 7]}},
            "surface": "function",
            "raw_arguments": None,
        }
        result, = context.host_call("host.tools.execute_batch", {"task": task, "calls": [call]})
        if not result["ok"]:
            raise ProtocolError(result["error"])
        recorded = result["output"]
    else:
        bundle = context.host_call("host.context.build", {"task": task})
        recorded = [
            {key: chunk[key] for key in ("source", "content", "metadata")}
            for chunk in bundle["chunks"] if chunk["source"].startswith("memory:")
        ]
    text = "MEMORY_RESULT " + json.dumps(recorded, sort_keys=True)
    output = {"text": text, "metadata": None}
    context.host_call("host.events.emit", {"event": {"TurnFinished": {"output": output}}})
    message = {
        "id": str(uuid.uuid4()), "role": "Assistant", "phase": None,
        "parts": [{"part_id": str(uuid.uuid4()), "provenance": "model", "scope": "conversation",
                   "payload": {"Text": {"text": text}}}],
        "name": None, "tool_call_id": None, "metadata": None,
    }
    return {"status": "success", "result": {
        "output": output, "new_messages": [message], "history_replacement": None, "compactions": [],
    }}


run_component(initialize, invoke)

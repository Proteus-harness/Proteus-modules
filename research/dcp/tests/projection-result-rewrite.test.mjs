import { test } from "node:test";
import assert from "node:assert/strict";
import { project } from "../src/messages.mjs";

test("pruning large tool output does not serialize its discarded payload", () => {
  const call = (id) => ({
    part_id: `call-${id}`,
    provenance: "model",
    scope: "conversation",
    payload: { ToolCall: { call: { id, name: "read_file", args: {}, raw_arguments: null } } },
  });
  const output = "ordinary file content\n".repeat(50_000);
  const result = (id) => ({
    part_id: id,
    provenance: "tool",
    scope: "conversation",
    payload: { ToolResult: { result: {
      call_id: id, ok: true, output, content: [{ Text: { text: output } }], metadata: { source: "fixture" },
    } } },
  });
  const rows = [
    { id: "owner", role: "Assistant", parts: [call("pruned"), call("retained")] },
    { id: "results", role: "Tool", parts: [result("pruned"), result("retained")] },
  ];
  const view = project(rows, rows, "session");
  view.messages[0].parts.find(part => part.callID === "pruned").state.output = "pruned";
  const stringify = JSON.stringify;
  let resultSerializations = 0;
  let restored;
  try {
    JSON.stringify = (value, ...options) => {
      if (value?.ToolResult) resultSerializations++;
      return stringify(value, ...options);
    };
    restored = view.restore();
  } finally {
    JSON.stringify = stringify;
  }

  const [pruned, retained] = restored[1].parts;
  assert.notEqual(pruned.part_id, rows[1].parts[0].part_id);
  assert.equal(pruned.scope, "request");
  assert.equal(pruned.provenance, "tool");
  assert.deepEqual(pruned.payload.ToolResult.result, {
    call_id: "pruned", ok: true, output: "pruned", content: [], metadata: { source: "fixture" },
  });
  assert.strictEqual(retained, rows[1].parts[1]);
  assert.equal(rows[1].parts[0].payload.ToolResult.result.output, output);
  assert.equal(rows[1].parts[0].payload.ToolResult.result.content[0].Text.text, output);
  assert.equal(resultSerializations, 0);
});

import { test } from "node:test";
import assert from "node:assert/strict";
import { project } from "../src/messages.mjs";

test("restoring tool calls does not re-encode arguments inside both envelopes", () => {
  const text = "generated output for a local fixture\n".repeat(30_000);
  const canonical = (id) => ({
    part_id: id, provenance: "model", scope: "conversation",
    payload: { ToolCall: { call: {
      id, name: "write_file", args: { path: "fixture.txt", data: { text } },
      raw_arguments: "original provider representation",
    } } },
  });
  const untouched = canonical("untouched");
  const edited = canonical("edited");
  const extra = canonical("extra");
  extra.payload.ToolCall.extra = "obsolete field";
  const native = [{ id: "owner", role: "Assistant", parts: [untouched, edited, extra] }];
  const view = project(native, native, "session");
  const [unchanged, changed] = view.messages[0].parts.filter(part => part.type === "tool");
  assert.notStrictEqual(unchanged.state.input, untouched.payload.ToolCall.call.args);
  changed.state.input.data.text += "edited";

  const stringify = JSON.stringify;
  let envelopes = 0;
  let restored;
  try {
    JSON.stringify = (value, ...options) => {
      if (value?.ToolCall) envelopes++;
      return stringify(value, ...options);
    };
    restored = view.restore()[0].parts;
  } finally {
    JSON.stringify = stringify;
  }

  assert.strictEqual(restored[0], untouched);
  assert.notEqual(restored[1].part_id, edited.part_id);
  assert.equal(restored[1].scope, "request");
  assert.equal(restored[1].provenance, edited.provenance);
  assert.equal(restored[1].payload.ToolCall.call.args.data.text, text + "edited");
  assert.equal(restored[1].payload.ToolCall.call.raw_arguments, null);
  assert.equal(edited.payload.ToolCall.call.args.data.text, text);
  assert.notEqual(restored[2].part_id, extra.part_id);
  assert.equal(restored[2].payload.ToolCall.extra, undefined);
  assert.equal(restored[2].payload.ToolCall.call.raw_arguments, extra.payload.ToolCall.call.raw_arguments);
  // An unknown wrapper still follows the previous serialization comparison.
  assert.equal(envelopes, 2);
});

import { test } from "node:test";
import assert from "node:assert/strict";
import { project } from "../src/messages.mjs";

test("restoring DCP text preserves part identity without encoding long text envelopes", (t) => {
  const text = 'Normal context line with "quotes", a slash \\ and Кириллица\n'.repeat(40_000);
  const part = (id, fields = {}) => ({
    part_id: id, provenance: "model", scope: "conversation",
    payload: { Text: { text, ...fields } },
  });
  const untouched = part("untouched");
  const edited = part("edited");
  const extra = part("extra", { unexpected: "legacy field" });
  const outer = part("outer");
  outer.payload.extra = "legacy field";
  const native = [{ id: "assistant", role: "Assistant", parts: [untouched, edited, extra, outer] }];
  const view = project(native, native, "session");
  view.messages[0].parts.find((row) => row.id === "edited").text = "shortened";

  const stringify = JSON.stringify;
  let canonicalEncodings = 0;
  let canonicalBytes = 0;
  const spy = t.mock.method(JSON, "stringify", (value, ...options) => {
    const encoded = stringify(value, ...options);
    if (value?.Text && !Object.hasOwn(value, "extra") && !Object.hasOwn(value.Text, "unexpected")) {
      canonicalEncodings++;
      canonicalBytes += Buffer.byteLength(encoded);
    }
    return encoded;
  });
  let restored;
  try {
    restored = view.restore()[0].parts;
  } finally {
    spy.mock.restore();
  }

  assert.strictEqual(restored[0], untouched);
  assert.deepEqual(restored[1].payload, { Text: { text: "shortened" } });
  assert.notEqual(restored[1].part_id, edited.part_id);
  assert.equal(restored[1].scope, "request");
  assert.equal(restored[1].provenance, "model");
  assert.equal(edited.payload.Text.text, text);
  for (const [index, original] of [[2, extra], [3, outer]]) {
    assert.notEqual(restored[index].part_id, original.part_id);
    assert.equal(restored[index].scope, "request");
    assert.deepEqual(restored[index].payload, { Text: { text } });
  }
  // Only the two canonical candidates for legacy envelopes require encoding.
  t.diagnostic(`canonical text encodings: ${canonicalEncodings}; encoded bytes: ${canonicalBytes}`);
  assert.equal(canonicalEncodings, 2);
});

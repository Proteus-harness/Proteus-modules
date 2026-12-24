import { test } from "node:test";
import assert from "node:assert/strict";
import { project } from "../src/messages.mjs";

test("DCP projects a long text-only chat without scanning again for tool links or copying observations", t => {
  let visits = 0, copies = 0;
  const observations = Array.from({ length: 20_000 }, () => ({ kind: "observation" }));
  observations[2] = { kind: "usage", last_tokens: 777 };
  observations[3] = { kind: "history_compacted" };
  observations[10] = { kind: "usage", last_tokens: 222 };
  observations[14] = { kind: "usage", last_tokens: 333 };
  const monitored = new Proxy(observations, { get(target, name, receiver) {
    if (name === "slice") copies++;
    return Reflect.get(target, name, receiver);
  } });
  const native = Array.from({ length: 50_000 }, (_, i) => {
    const parts = [{ part_id: `text-${i}`, provenance: "model", scope: "conversation",
      payload: { Text: { text: "ordinary text" } } }];
    return { id: `row-${i}`, role: i % 2 ? "Assistant" : "User", get parts() {
      visits++;
      return parts;
    } };
  });
  const view = project(native, native, "session", undefined, monitored);
  assert.equal(view.messages.length, native.length);
  assert.equal(view.messages.at(-1).info.tokens.output, 333);
  assert.equal(view.messages.at(-3).info.tokens.output, 0);
  assert.equal(view.messages.at(-1).parts.at(-1).text, "ordinary text");
  t.diagnostic(`history parts reads: ${visits}; observation array clones: ${copies}`);
  assert.equal(visits, 4 * native.length);
  assert.equal(copies, 0);
});

test("DCP ignores usage before the last compaction and never assigns it to a summary", () => {
  const part = provenance => ({ part_id: provenance, provenance, scope: "conversation",
    payload: { Text: { text: "context" } } });
  const native = [
    { id: "output", role: "Assistant", parts: [part("model")] },
    { id: "summary", role: "Assistant", parts: [part("compactor")] },
  ];
  const before = { kind: "usage", last_tokens: 400 };
  const checkpoint = { kind: "history_compacted" };
  assert.deepEqual(project(native, native, "s", undefined, [before, checkpoint]).messages
    .map(row => row.info.tokens.output), [0, 0]);
  assert.deepEqual(project(native, native, "s", undefined, [before, checkpoint, { kind: "usage", last_tokens: 800 }])
    .messages.map(row => row.info.tokens.output), [800, 0]);
});

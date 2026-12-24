import test from "node:test";
import assert from "node:assert/strict";
import { compactionToolResultIndex } from "../tool-result-index.mjs";

test("Stop interrupts indexing one durable row containing many parts", async () => {
    const controller = new AbortController();
    const stop = new Error("Stop");
    let visits = 0;
    const part = { get payload() {
        if (++visits === 1) setImmediate(() => controller.abort(stop));
        return { Text: { text: "ordinary already loaded content" } };
    } };
    await assert.rejects(compactionToolResultIndex([{ parts: Array(50_000).fill(part) }], controller.signal),
        error => error === stop);
    assert.ok(visits > 0 && visits <= 1024);
});

test("reverse tool result index retains sparse offsets and per-call ownership", async () => {
    const result = (call_id, label) => ({ payload: { ToolResult: { result: { call_id, label } } } });
    const call = id => ({ payload: { ToolCall: { call: { id } } } });
    const before = result("a", "first");
    const after = result("a", "last");
    const messages = [{ parts: [call("a"), , before] }, , { parts: [call("a"), after] }];
    const { results, position } = await compactionToolResultIndex(messages);
    assert.equal(position, 5);
    assert.deepEqual([...results], [[1, after.payload.ToolResult.result], [4, before.payload.ToolResult.result]]);
});

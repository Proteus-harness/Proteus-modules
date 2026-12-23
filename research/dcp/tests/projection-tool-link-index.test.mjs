import { test } from "node:test";
import assert from "node:assert/strict";
import { project } from "../src/messages.mjs";

test("result linking does not repeatedly scan a large parallel tool batch", () => {
    const count = 512;
    const calls = Array.from({ length: count }, (_, i) => ({
        part_id: `call-${i}`,
        payload: { ToolCall: { call: { id: String(i), name: "read_file", args: {} } } },
    }));
    const rows = calls.map((_, i) => ({
        part_id: `result-${i}`,
        payload: { ToolResult: { result: { call_id: String(i), ok: true, output: "original" } } },
    }));
    const inputs = [
        { id: "owner", role: "Assistant", parts: calls },
        { id: "results", role: "Tool", parts: rows },
    ];
    let comparisons = 0;
    const find = Array.prototype.find;
    const projection = (() => {
        Array.prototype.find = function (predicate, receiver) {
            return find.call(this, (part, index, parts) => {
                if (this[0]?.type === "step-start") comparisons++;
                return predicate.call(receiver, part, index, parts);
            });
        };
        try {
            return project(inputs, inputs, "s");
        } finally {
            Array.prototype.find = find;
        }
    })();
    for (const part of projection.messages[0].parts) {
        if (part.type === "tool") part.state.output = `updated-${part.callID}`;
    }
    const restored = projection.restore();
    assert.deepEqual(restored[1].parts.map(part => part.payload.ToolResult.result.output),
                     rows.map((_, i) => `updated-${i}`));
    assert.ok(comparisons <= count, `compared ${comparisons} parts for ${count} linked results`);
});

test("indexed result linking picks the first projected part for a repeated ID", () => {
    const call = (id, part_id) => ({
        part_id,
        payload: { ToolCall: { call: { id, name: "read_file", args: {} } } },
    });
    const inputs = [
        { id: "owner", role: "Assistant", parts: [
            call("repeat", "first"),
            ...Array.from({length: 16}, (_, i) => call(String(i), `call-${i}`)),
            call("repeat", "last"),
        ] },
        { id: "results", role: "Tool", parts: [{
            part_id: "result",
            payload: { ToolResult: { result: { call_id: "repeat", ok: true, output: "original" } } },
        }] },
    ];
    const projection = project(inputs, inputs, "s");
    const repeats = projection.messages[0].parts.filter(part => part.callID === "repeat");
    repeats[0].state.output = "first";
    repeats[1].state.output = "last";
    assert.equal(projection.restore()[1].parts[0].payload.ToolResult.result.output, "first");
});

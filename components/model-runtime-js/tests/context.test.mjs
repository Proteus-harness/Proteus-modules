import { test } from "node:test";
import assert from "node:assert/strict";
import { isAssistantDisplayRecord } from "../context.mjs";

test("display record checks do not enumerate ordinary assistant content", () => {
    const message = { role: "Assistant" };
    const cases = [
        [{ Citation: { citation: { title: "doc" } } }, true],
        [{ Citation: { citation: { title: "doc" } }, Text: { text: "also content" } }, false],
        [{ HostedToolActivity: { activity: {
            id: "activity", kind: "file_search", status: { state: "completed" },
            queries: ["needle"], results: [],
        } } }, true],
        [{ HostedToolActivity: { activity: {
            id: "activity", kind: "file_search", status: { state: "in_progress" },
            queries: ["needle"], results: [],
        } } }, false],
    ];
    const ordinary = Array.from({ length: 50_000 }, (_, i) => ({ Text: { text: String(i) } }));
    const keys = Object.keys;
    let enumerations = 0;
    Object.keys = value => { enumerations++; return keys(value); };
    try {
        for (const payload of ordinary) assert.equal(isAssistantDisplayRecord(message, payload), false);
        for (const [payload, expected] of cases) assert.equal(isAssistantDisplayRecord(message, payload), expected);
    } finally {
        Object.keys = keys;
    }
    assert.equal(enumerations, 4);
});

import test from "node:test";
import assert from "node:assert/strict";
import { canonicalToolResult } from "../canonical-tool-result.mjs";

test("large unstructured error serializes its body once for both fields", () => {
    const value = { detail: "ordinary test failure 🧪\n".repeat(65536), retryable: false };
    const expected = JSON.stringify(value);
    let passes = 0;
    const stringify = JSON.stringify;
    JSON.stringify = function (candidate, ...args) {
        if (candidate === value) passes++;
        return stringify.call(this, candidate, ...args);
    };
    let result;
    try { result = canonicalToolResult({ id: "failed", result: { type: "error", value } }).ToolResult.result; }
    finally { JSON.stringify = stringify; }
    assert.equal(result.ok, false);
    assert.equal(result.call_id, "failed");
    assert.ok(result.output === expected && result.error === expected);
    assert.deepEqual(result.content, []);
    assert.equal(passes, 1);
});

test("string errors and structured content keep independent wire display fields", () => {
    const project = (type, value) => canonicalToolResult({ id: "row", result: { type, value } }).ToolResult.result;
    const literal = project("error", "can't run");
    assert.equal(literal.output, "can't run");
    assert.equal(literal.error, JSON.stringify("can't run"));
    const content = [{ type: "text", text: "summary" }, { type: "file", mime: "image/png", uri: "data:image/png;base64,AA==" }];
    const structured = project("error", { error: { message: "upstream" }, content });
    assert.equal(structured.output, "summary");
    assert.equal(structured.error, "upstream");
    assert.deepEqual(structured.content, [{ type: "image", mime_type: "image/png", data: "AA==" }]);
    assert.equal(project("success", { result: 17 }).error, null);
});

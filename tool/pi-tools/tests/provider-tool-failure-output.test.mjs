import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { piModelProjector, piMessages } from "../../../components/pi-runtime-js/messages.mjs";
import { piResultFields } from "../../../components/pi-runtime-js/tool-result.mjs";

const model = { id: "fixture", provider: "fixture", api: "fixture" };
const call = { id: "call", name: "shell", args: {} };
const assistant = { role: "Assistant", parts: [{ payload: { ToolCall: { call } } }] };
const row = result => ({ role: "Tool", parts: [{ payload: { ToolResult: { result } } }] });
const base = { call_id: "call", ok: false, output: "", error: null, content: [], metadata: null };
const text = text => ({ type: "text", text });

function failedLocalCommand() {
    const result = spawnSync(process.execPath, ["-e",
        'console.log("checking version"); console.error("fixture: expected version 2"); process.exit(1)'],
        { encoding: "utf8" });
    assert.equal(result.status, 1);
    // Modules shell result.rs returns status separately from joined stdout/stderr.
    return { ...base, output: [result.stdout, result.stderr].join("\n"),
        error: "process exited with code " + result.status };
}

const projectors = [
    ["next model request", result => {
        const project = piModelProjector(model);
        project(assistant);
        return project(row(result));
    }],
    ["resumed history", result => piMessages([assistant, row(result)], model)[1]],
];
for (const [route, project] of projectors) {
    test(route + " retains failed shell diagnostics and tool identity", () => {
        const result = failedLocalCommand(), saved = structuredClone(result);
        const actual = project(result);
        assert.equal(actual.role, "toolResult");
        assert.equal(actual.toolName, "shell");
        assert.equal(actual.toolCallId, "call");
        assert.equal(actual.isError, true);
        assert.deepEqual(actual.content, [text(result.error), text(result.output)]);
        assert.deepEqual(result, saved);
    });
}

test("explicit empty failure status does not hide nonempty primary output", () => {
    assert.deepEqual(piResultFields({ ...base, error: "", output: "stderr" }).content, [text("stderr")]);
});

test("preserve existing success, single messages, duplicate suppression and structured result ordering", () => {
    for (const [result, expected] of [
        [{ ...base, ok: true, output: "stdout" }, ["stdout"]],
        [{ ...base, error: "error", output: "error" }, ["error"]],
        [{ ...base, error: "error" }, ["error"]],
        [{ ...base, output: "stdout" }, ["stdout"]],
        [base, []],
    ]) {
        assert.deepEqual(piResultFields(result).content, expected.map(text));
    }
    const projected = piResultFields({ ...base, error: "status", content: [
        { type: "json", value: { key: "value" } },
        { type: "image", mime_type: "image/png", data: "file" },
    ], metadata: { "pi/details": { exact: true }, "pi/structured_content": { count: 2 } } }, "live");
    assert.deepEqual(projected, { content: [text("status"), text('{"key":"value"}'),
        { type: "image", mimeType: "image/png", data: "file" }],
        details: { exact: true }, structuredContent: { count: 2 } });
});

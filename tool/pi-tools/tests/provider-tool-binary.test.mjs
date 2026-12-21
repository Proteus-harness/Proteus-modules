import assert from "node:assert/strict";
import { test } from "node:test";
import { piResultFields } from "../../../components/pi-runtime-js/tool-result.mjs";
import { piMessages, piModelProjector } from "../../../components/pi-runtime-js/messages.mjs";

const model = { id: "synthetic-model", api: "synthetic-api", provider: "synthetic-provider" };
const call = { id: "read-1", name: "read", args: { path: "ordinary.pdf" } };
const pdf = { type: "binary", mime_type: "application/pdf", data: "JVBERi0xLjcK" };
const note = { type: "text", text: "[Binary attachment omitted from Pi model context: only text and images are supported.]" };
const result = { call_id: call.id, ok: true, output: "PDF read successfully",
    content: [pdf, { type: "text", text: "tool text" }], error: null,
    metadata: { "pi/details": { stored: true }, "pi/structured_content": { pages: 1 } } };

const message = (id, role, payload) => ({ id, role, name: null, metadata: null, parts: [{ payload }] });
const expected = [{ type: "text", text: result.output }, note, { type: "text", text: "tool text" }];

test("a mixed-profile PDF tool result remains successful in Pi's live projection", () => {
    const snapshot = JSON.stringify(result);
    const live = piResultFields(result, "live");
    assert.deepEqual(live.content, expected);
    assert.deepEqual(live.details, { stored: true });
    assert.deepEqual(live.structuredContent, { pages: 1 });
    assert.equal(JSON.stringify(result), snapshot);
});

test("restoring a mixed-profile PDF result does not lose the remaining canonical history", () => {
    // OpenCode read exposes successful PDF results as canonical binary. The
    // bytes remain in the result returned by the tool and in its journal row.
    const history = [
        message("request-1", "User", { Text: { text: "Read ordinary.pdf" } }),
        message("assistant-1", "Assistant", { ToolCall: { call } }),
        message("result-1", "Tool", { ToolResult: { result } }),
        message("request-2", "User", { Text: { text: "Continue with the other task" } }),
    ];
    const snapshot = JSON.stringify(history);
    const restored = JSON.parse(snapshot);
    const provider = piModelProjector(model);
    for (const projected of [piMessages(restored, model), restored.map(row => provider(row))]) {
        assert.deepEqual(projected[2].content, expected);
        assert.equal(projected[2].toolCallId, call.id);
        assert.equal(projected[2].toolName, "read");
        assert.equal(projected[2].isError, false);
        assert.equal(Object.hasOwn(projected[2], "structuredContent"), false);
        assert.equal(projected[3].role, "user");
        assert.ok(!JSON.stringify(projected).includes(pdf.data));
    }
    assert.equal(JSON.stringify(restored), snapshot);
    assert.equal(JSON.stringify(history), snapshot);
});

test("ordinary text, JSON and images are unchanged and unknown tool blocks remain rejected", () => {
    const normal = { ...result, ok: false, error: "tool failure", content: [
        { type: "text", text: "detail" }, { type: "json", value: { count: 1 } },
        { type: "image", mime_type: "image/png", data: "cGl4ZWw=" },
    ] };
    assert.deepEqual(piResultFields(normal).content, [
        { type: "text", text: "tool failure" }, { type: "text", text: normal.output },
        { type: "text", text: "detail" },
        { type: "text", text: '{"count":1}' }, { type: "image", mimeType: "image/png", data: "cGl4ZWw=" },
    ]);
    assert.throws(() => piResultFields({ ...result, content: [{ type: "unknown" }] }), /Unsupported tool content: unknown/);
});

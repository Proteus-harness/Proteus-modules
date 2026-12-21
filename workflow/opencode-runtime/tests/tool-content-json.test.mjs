import test from "node:test";
import assert from "node:assert/strict";
import { LanguageModel } from "@opencode/ai";
import { toNativeRequest } from "../../../model/opencode-provider/messages.mjs";
import { nativeContext } from "../context-projection.mjs";
import { modelToolContent } from "../../../components/model-runtime-js/opencode/tools.mjs";

const input = {
    request: { response_format: "Text", tool_choice: "None", limits: {}, sampling: {}, cache: {}, model: { provider: "openai", model: "synthetic-model" },
        reasoning: {}, instructions: [], tools: [] },
};
const call = { id: "status-call", name: "status", args: {}, surface: "function" };
const result = { call_id: call.id, ok: true, output: "workspace status", error: null, metadata: null,
    content: [{ type: "text", text: "before" }, { type: "json", value: { ready: true, count: 2, details: null } },
        { type: "image", mime_type: "image/png", data: "cGl4ZWw=" }, { type: "text", text: "after" }] };
const message = (id, role, payload) => ({ id, role, parts: [{ payload }] });
const history = value => [
    message("user", "User", { Text: { text: "Report the workspace status" } }),
    message("assistant", "Assistant", { ToolCall: { call } }),
    message("tool", "Tool", { ToolResult: { result: value } }),
];

test("OpenCode context estimation and compaction accept the structured JSON already supported by its model", async () => {
    const messages = history(result);
    const previous = JSON.stringify(messages);
    const native = await nativeContext(input, messages);
    const [tool] = native.messages[1].content;
    assert.equal(tool.id, call.id);
    assert.equal(tool.state.status, "completed");
    const expected = [{ type: "text", text: "workspace status" }, { type: "text", text: "before" },
        { type: "text", text: '{"ready":true,"count":2,"details":null}' },
        { type: "file", mime: "image/png", uri: "data:image/png;base64,cGl4ZWw=" },
        { type: "text", text: "after" }];
    assert.deepEqual(tool.state.content, expected);
    assert.deepEqual(modelToolContent(result, message => { throw new Error(message); }), expected);
    assert.equal(JSON.stringify(messages), previous);
});

test("unsupported binary and invalid image content are still rejected", async () => {
    for (const content of [
        [{ type: "binary", mime_type: "application/octet-stream", data: "cGRm" }],
        [{ type: "binary", mime_type: "application/pdf", data: "" }],
        [{ type: "binary", mime_type: "application/pdf", data: null }],
        [{ type: "image", mime_type: "image/png", data: null }],
    ]) await assert.rejects(nativeContext(input, history({ ...result, content })),
        /Unsupported canonical OpenCode tool-result content/);
});

const pdf = { type: "binary", mime_type: "application/pdf", data: "JVBERi0xLjcK" };
const pdfHistory = () => [...history({ ...result, content: [
    { type: "text", text: "before" }, pdf, { type: "text", text: "after" },
] }), message("next", "User", { Text: { text: "Continue the session" } })];
const pdfProjection = ["workspace status", "before",
    "[PDF attachment retained in the tool result but omitted from OpenCode model context.]",
    "after"].map(text => ({ type: "text", text }));

test("a retained PDF tool result does not block OpenCode compaction", async () => {
    const messages = pdfHistory();
    const prior = JSON.stringify(messages);
    const native = await nativeContext(input, messages);
    assert.deepEqual(native.messages[1].content[0].state.content, pdfProjection);
    assert.equal(JSON.stringify(messages), prior);
});

test("a retained PDF tool result does not prevent the next model request", async () => {
    const messages = pdfHistory();
    const prior = JSON.stringify(messages);
    const next = await toNativeRequest({ ...input.request, messages }, LanguageModel.make({ id: "synthetic", provider: "test", route: { id: "openai-chat", providerMetadataKey: "test" } }));
    assert.deepEqual(next.messages[2].content[0].result.value, pdfProjection);
    assert.equal(next.messages[3].id, "next");
    assert.equal(JSON.stringify(messages), prior);
    assert.ok(!JSON.stringify(next).includes(pdf.data));
});

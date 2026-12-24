import test from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";

// This test isolates the real context fold from model creation and prompt SDKs.
const hook = registerHooks({
    resolve(specifier, context, next) {
        if (context.parentURL?.endsWith("/context-projection.mjs")) {
            const stub = specifier === "@opencode/ai" ? "export const LanguageModel = { make: model => model }"
                : specifier === "./system-prompt.mjs" ? "export async function nativeSystemPrompt() { return 'fixture'; }"
                : null;
            if (stub) return { url: "data:text/javascript," + encodeURIComponent(stub), shortCircuit: true };
        }
        return next(specifier, context);
    },
});
const { nativeContext } = await import("../context-projection.mjs");
hook.deregister();

const input = { request: { model: { provider: "opencode-go", model: "model" } } };
test("Stop bounds forward projection inside one large assistant message", async t => {
    const controller = new AbortController();
    const reason = new Error("Stop");
    const size = 50_000;
    let indexed = 0, projected = 0;
    const part = { get payload() {
        if (indexed < size) indexed++;
        else if (++projected === 1) setImmediate(() => controller.abort(reason));
        return { Text: { text: "ordinary visible text" } };
    } };
    const rows = [{ id: "assistant", role: "Assistant", parts: Array(size).fill(part) }];
    const outcome = await nativeContext(input, rows, {}, undefined, controller.signal)
        .then(value => ({ value }), error => ({ error }));
    t.diagnostic(`indexed=${indexed}; projected=${projected}`);
    assert.equal(indexed, size);
    assert.ok(projected > 0 && projected <= 1024);
    assert.equal(outcome.error, reason);
});

test("batched projection preserves sparse part offsets and tool results", async () => {
    const parts = Array(2050);
    parts[0] = { payload: { Text: { text: "start" } } };
    parts[2048] = { payload: { ToolCall: { call: { id: "read-a", name: "read", args: { path: "notes" } } } } };
    parts[2049] = { payload: { ReasoningSummary: { text: "end" } } };
    const messages = [{ id: "assistant", role: "Assistant", parts },
        { id: "result", role: "Tool", parts: [{ payload: { ToolResult: { result:
            { call_id: "read-a", output: "saved", ok: true } } } }] }];
    const small = await nativeContext(input, messages);
    const batched = await nativeContext(input, messages, {}, undefined, new AbortController().signal);
    assert.deepEqual(batched, small);
    assert.deepEqual(batched.messages[0].content, [
        { type: "text", text: "start" },
        { type: "tool", id: "read-a", name: "read", state: { status: "completed",
            input: { path: "notes" }, content: [{ type: "text", text: "saved" }] } },
        { type: "reasoning", text: "end" },
    ]);
});

for (const role of ["System", "Developer", "User"]) {
    test(`Stop bounds forward projection inside one large ${role} message`, async t => {
        const controller = new AbortController();
        const reason = new Error("Stop");
        const size = 50_000;
        let reads = 0;
        const part = { get payload() {
            if (++reads === size + 1) setImmediate(() => controller.abort(reason));
            return { Text: { text: "ordinary visible text" } };
        } };
        const rows = [{ id: "wide", role, parts: Array(size).fill(part) }];
        const error = await nativeContext(input, rows, {}, undefined, controller.signal)
            .then(() => null, error => error);
        t.diagnostic(`projected=${reads - size}`);
        assert.equal(error, reason);
        assert.equal(reads - size, 1024);
    });
}

test("wide user projection retains sparse text, inline files and media-error precedence", async () => {
    const parts = Array(2050);
    parts[0] = { payload: { Text: { text: "start" } } };
    parts[1025] = { payload: { Image: { image: { mime_type: "image/png", data: "abcd" } } } };
    parts[2049] = { payload: { Context: { chunk: { content: "end" } } } };
    const project = signal => nativeContext(input, [{ id: "user", role: "User", parts }], {}, undefined, signal);
    const batched = await project(new AbortController().signal);
    assert.deepEqual(batched, await project());
    assert.equal(batched.messages[0].text, "start\nend");
    assert.deepEqual(batched.messages[0].files, [{ mime: "image/png", data: "abcd", source: { type: "inline" } }]);
    parts[0] = { payload: { Unknown: {} } };
    parts[2049] = { payload: { Image: { image: { mime_type: "image/png" } } } };
    await assert.rejects(project(new AbortController().signal), /non-inline image/);
});

test("wide User rows project text and inline files in one forward visit", async t => {
    const size = 50_000;
    let payloadReads = 0;
    const text = { get payload() {
        payloadReads++;
        return { Text: { text: "line" } };
    } };
    const file = { get payload() {
        payloadReads++;
        return { Image: { image: { mime_type: "image/png", data: "abcd" } } };
    } };
    const parts = Array(size).fill(text);
    parts[25_000] = file;
    const { messages: [user] } = await nativeContext(
        input, [{ id: "user", role: "User", parts }], {}, undefined, new AbortController().signal,
    );
    assert.equal(user.text, "line\n".repeat(size - 2) + "line");
    assert.deepEqual(user.files, [{ mime: "image/png", data: "abcd", source: { type: "inline" } }]);
    t.diagnostic(`payload reads: ${payloadReads}, including the separate reverse index`);
    assert.equal(payloadReads, 2 * size);
});

function toolHistory(content) {
    return [{ id: "assistant", role: "Assistant", parts: [
        { payload: { ToolCall: { call: { id: "read", name: "read", args: {} } } } },
        { payload: { Text: { text: "after the call" } } },
    ] }, { id: "result", role: "Tool", parts: [
        { payload: { ToolResult: { result: { call_id: "read", output: "saved", ok: true, content } } } },
    ] }];
}

test("Stop bounds compaction projection inside one wide tool result", async t => {
    const controller = new AbortController();
    const reason = new Error("Stop during attached tool text");
    let visits = 0;
    const blocks = Array(50_000).fill({ type: "text", get text() {
        if (++visits === 1) setImmediate(() => controller.abort(reason));
        return "retained text";
    } });
    const error = await nativeContext(input, toolHistory(blocks), {}, undefined, controller.signal)
        .then(() => null, error => error);
    t.diagnostic(`tool-result block visits: ${visits}`);
    assert.equal(error, reason);
    assert.equal(visits, 1024);
});

test("batched tool results retain sparse slots and ordering with surrounding messages", async () => {
    const blocks = Array(2050);
    blocks[0] = { type: "text", text: "first" };
    blocks[2049] = { type: "json", value: { last: true } };
    const history = toolHistory(blocks);
    const paged = await nativeContext(input, history, {}, undefined, new AbortController().signal);
    assert.deepEqual(paged, await nativeContext(input, history));
    assert.deepEqual(paged.messages[0].content[0].state.content, [
        { type: "text", text: "saved" },
        { type: "text", text: "first" },
        { type: "text", text: '{"last":true}' },
    ]);
    assert.equal(paged.messages[0].content[1].text, "after the call");
});

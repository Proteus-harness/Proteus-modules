import { test } from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { setImmediate as yieldIO } from "node:timers/promises";

const hooks = registerHooks({
    resolve(specifier, context, next) {
        if (context.parentURL?.endsWith("/opencode-provider/messages.mjs") &&
            specifier.endsWith("/@opencode/ai/dist/index.js")) {
            return { shortCircuit: true, url: "data:text/javascript," +
                encodeURIComponent("export const LLM = { request: value => value }; export const Media = {};") };
        }
        return next(specifier, context);
    },
});
const { toNativeRequest } = await import("../messages.mjs");
hooks.deregister();

function request(content, ok = true) {
    const call_id = "results";
    const tool = { call_id, ok, output: "leading", error: "reported failure", content };
    return {
        response_format: "Text", tool_choice: "None", limits: {}, sampling: {}, cache: {},
        instructions: [], tools: [],
        messages: [{ id: "row", name: "search", role: "Tool", parts: [{ payload: { ToolResult: { result: tool } } }] }],
    };
}

test("Stop reaches one wide OpenCode model-bound tool result before it consumes every block", async t => {
    const count = 50_000;
    const controller = new AbortController();
    const stopped = new Error("Stopped during tool-result presentation");
    let projected = 0;
    const content = Array.from({ length: count }, (_, i) => ({
        type: "text",
        get text() {
            if (++projected === 1) setImmediate(() => controller.abort(stopped));
            return "matching row " + i;
        },
    }));
    let failure;
    try {
        await toNativeRequest(request(content), {}, { signal: controller.signal });
    } catch (error) {
        failure = error;
    }
    await yieldIO();
    t.diagnostic(`tool-result content blocks projected before Stop: ${projected}`);
    assert.equal(failure, stopped);
    assert.ok(projected > 0 && projected <= 1024);
});

test("wide tool-result presentation retains error envelope, ordered JSON and text", async () => {
    const content = Array.from({ length: 2049 }, (_, i) => i % 2
        ? { type: "text", text: `ordinary ${i}` }
        : { type: "json", value: { i, text: "été" } });
    const input = request(content, false);
    const uncancellable = await toNativeRequest(input, {});
    const cancellable = await toNativeRequest(input, {}, { signal: new AbortController().signal });
    assert.deepEqual(cancellable, uncancellable);
    const { result } = cancellable.messages[0].content;
    assert.equal(result.type, "error");
    assert.deepEqual(result.value.error, { message: "reported failure" });
    assert.equal(result.value.content[0].text, "leading");
    assert.equal(result.value.content[1].text, '{"i":0,"text":"été"}');
    assert.equal(result.value.content[2].text, "ordinary 1");
});

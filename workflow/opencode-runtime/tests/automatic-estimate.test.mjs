import test from "node:test";
import assert from "node:assert/strict";
import { estimatePrompt } from "@opencode/core/session/compaction";
import { canonical } from "../../../components/module-runtime-js/canonical.mjs";
import { createCompactionExport } from "../compaction.mjs";
import { nativeContext } from "../context-projection.mjs";
import { reply } from "../../../tests/fixtures/workflow-model.mjs";

const binding = (config = {}) => ({ slot: "hook", module_id: "opencode_compact",
    contract_version: "v1", composition: "ordered_many", module_config: config });
function fixture(historyLength, windowTokens = 200_000) {
    const messages = Array.from({ length: historyLength }, (_, i) =>
        canonical(i % 2 ? "Assistant" : "User", { Text: { text: "Stored row " + i } }, i % 2 ? "model" : "user"));
    const schema = { type: "object", properties: { file: { type: "string" } } };
    const request = { model: { provider: "opencode-go", model: "deepseek-v4.1-flash" },
        messages, instructions: [], tools: [{ name: "read", description: "Read a file", input_schema: schema }],
        limits: {}, reasoning: {} };
    return { schema, input: { event: { event: "before_context",
        input: { messages, request, token_estimate: null, window_tokens: windowTokens, reason: "opencode_before_sampling" },
        output: { messages, changed: false, user_message_replacements: [] },
    } } };
}

test("a below-threshold broker auto-compaction estimates the unmeasured history only once", async t => {
    const { input, schema } = fixture(10_001);
    const original = JSON.stringify;
    let calls = 0;
    t.mock.method(JSON, "stringify", (value, ...args) => {
        if (value === schema) calls++;
        return original(value, ...args);
    });
    const invocation = { signal: new AbortController().signal,
        hostCall() { assert.fail("A no-op must not call the model"); } };
    for (const [options, expected] of [[{}, 2], [{ jsonLineInput: true }, 1]]) {
        calls = 0;
        const result = await createCompactionExport(binding(), options).invoke("hook.invoke", input, invocation);
        t.diagnostic(`estimates for ${options.jsonLineInput ? "broker" : "direct"}: ${calls}`);
        assert.deepEqual(result, { result: { action: "continue" } });
        assert.equal(calls, expected, "each estimator serializes the selected tool schema once");
    }
});

test("a completed unmeasured broker auto-compaction reports the unchanged native estimate", async () => {
    const { input } = fixture(3, 20_000);
    input.event.output.messages[0].parts[0].payload.Text.text = "Earlier work. ".repeat(20_000);
    const source = structuredClone(input);
    const expected = estimatePrompt(await nativeContext(input.event.input, input.event.output.messages));
    let calls = 0;
    const result = await createCompactionExport(binding(), { jsonLineInput: true }).invoke("hook.invoke", input, {
        signal: new AbortController().signal,
        async hostCall(method, { request }) {
            assert.equal(method, "host.model.complete");
            assert.deepEqual(request.tools, []);
            calls++;
            return reply("## Objective\n- Continue\n\n## Next Move\n1. Finish.");
        },
    });
    assert.equal(result.result.action, "context_preparation");
    assert.equal(calls, 1);
    assert.deepEqual(result.result.output.metadata.prompt_estimate, expected);
    assert.equal(result.result.output.original_token_estimate, expected.measured + expected.estimated);
    assert.deepEqual(input, source);

    const failure = { kind: "session_budget_exceeded", message: "Budget exhausted", completed_messages: [] };
    for (const options of [{}, { jsonLineInput: true }]) {
        calls = 0;
        await assert.rejects(createCompactionExport(binding(), options).invoke("hook.invoke", input, {
            signal: new AbortController().signal,
            async hostCall(method) {
                assert.equal(method, "host.model.complete");
                calls++;
                throw Object.assign(new Error(failure.message), { data: failure });
            },
        }), error => error.data === failure && error.message.includes(failure.message));
        assert.equal(calls, 1);
    }
    assert.deepEqual(input, source);
});

test("legacy usage without cache counters still refuses before requesting a summary", async () => {
    const { input } = fixture(3, 20_000);
    input.event.output.messages[1].metadata = { opencode_tokens: { input: 12 } };
    const invocation = { signal: new AbortController().signal,
        hostCall() { assert.fail("Invalid legacy usage must fail before any model call"); } };
    for (const options of [{}, { jsonLineInput: true }]) {
        await assert.rejects(createCompactionExport(binding(), options).invoke("hook.invoke", input, invocation),
            { name: "TypeError", message: "Cannot read properties of undefined (reading 'read')" });
    }
});

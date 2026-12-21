import test from "node:test";
import assert from "node:assert/strict";
import { Plugin as InputRepair } from "@opencode/core/plugin/tool-input-repair";
import { createBrokerWorkflowExport, workflow } from "../workflow.mjs";
import { readSelection } from "./read-selection-fixture.mjs";
import { message, reply } from "../../../tests/fixtures/workflow-model.mjs";

const binding = { slot: "workflow", module_id: "opencode_loop", contract_version: "v1", composition: "select_one", module_config: {} };
const toolCall = (id, name, args, raw_arguments = null) => ({ id, name, args, raw_arguments, surface: "function" });
const examples = [
    toolCall("first", "read", { path: "notes.txt", offset: "2", limit: null }),
    toolCall("second", "inspect", { verbose: "true" }),
    toolCall("third", "read", { path: "ignored.txt" }, '{"path":"other.txt","offset":"3"}'),
];
const expectedExamples = [
    { path: "notes.txt", offset: 2 },
    { verbose: true },
    { path: "other.txt", offset: 3 },
];
const toolCalls = Array.from({ length: 8 }, (_, i) => ({ ...examples[i % examples.length], id: "call-" + i }));
const expected = toolCalls.map((_, i) => expectedExamples[i % expectedExamples.length]);

async function run(calls, direct = false) {
    const select = readSelection("read file", { supports_parallel_tool_calls: false });
    const trace = [];
    let steps = 0;
    let pending;
    const params = {
        task: { cwd: "/work", text: "read and inspect" },
        history: [message("User", "Read the notes and inspect their summary.")],
        runtime: {
            instructions: [], max_input_tokens: 128_000,
            model_ref: { provider: "openai_codex", model: "gpt-6.1-sol" },
            reasoning: { effort: "high", summary: true },
        },
    };
    const invocation = {
        signal: new AbortController().signal,
        async hostCall(method, params) {
            switch (method) {
                case "host.events.emit": return {};
                case "host.context.build": return { chunks: [], token_estimate: null };
                case "host.tools.select": {
                    const selected = select();
                    selected.output.tools.push({
                        name: "inspect", description: "Inspect summary",
                        input_schema: { type: "object", properties: { verbose: { type: "boolean" } } },
                        supports_parallel_tool_calls: false,
                    });
                    return selected;
                }
                case "host.context.prepare": return { output: { messages: params.input.messages, changed: false }, target: null };
                case "host.model.stream.start":
                    pending = ++steps === 1 ? {
                        ...reply(""), finish_reason: "ToolCalls", tool_calls: calls,
                        messages: [{ ...message("Assistant", ""), parts: calls.map(call => ({
                            part_id: call.id, provenance: "model", scope: "conversation", payload: { ToolCall: { call } },
                        })) }],
                    } : reply("done");
                    return { stream_id: "repair-batch" };
                case "host.model.stream.next": return { type: "response", response: pending };
                case "host.history.checkpoint":
                    if (params.tool_results.length) trace.push(["checkpoint", params.tool_results.map(binding => binding.execution_call)]);
                    return { revision: null };
                case "host.tools.execute":
                    trace.push(["execute", params.call]);
                    return { call_id: params.call.id, ok: true, output: params.call.id, error: null, content: [], metadata: null };
                default: throw new Error(method);
            }
        },
    };
    const result = direct ? await workflow(params, invocation) : await createBrokerWorkflowExport(binding).invoke("run", params, invocation);
    return { result, trace };
}

test("broker registers native repair once for mixed tool calls and preserves the direct workflow's repair contract", async t => {
    const { effect } = InputRepair;
    const registration = t.mock.method(InputRepair, "effect", function (...args) { return effect.apply(this, args); });
    const direct = await run(toolCalls, true);
    assert.equal(registration.mock.callCount(), toolCalls.length);
    registration.mock.resetCalls();
    const broker = await run(toolCalls);
    assert.equal(broker.result.status, "success", JSON.stringify(broker.result.failure));
    assert.equal(broker.result.result.output.text, "done");
    assert.deepEqual(broker.trace, direct.trace);
    const [[phase, checked], ...executed] = broker.trace;
    assert.equal(phase, "checkpoint");
    assert.deepEqual(checked.map(call => call.args), expected);
    assert.deepEqual(checked.map(call => JSON.parse(call.raw_arguments)), expected);
    assert.deepEqual(executed, checked.map(call => ["execute", call]));
    assert.equal(registration.mock.callCount(), 1, "one native repair registration per large tool batch");
    registration.mock.resetCalls();
    const smallBatch = await run(toolCalls.slice(0,3));
    assert.equal(smallBatch.result.status, "success");
    assert.equal(registration.mock.callCount(), 3, "small batches retain the per-call path");
});

test("a malformed raw argument preserves the direct failure and never checkpoints or executes a tool", async () => {
    const calls = toolCalls.map((call, i) => i === 1 ? { ...call, raw_arguments: "{" } : call);
    const direct = await run(calls, true);
    const broker = await run(calls);
    assert.equal(direct.result.status, "error");
    assert.deepEqual(broker, direct);
    assert.deepEqual(broker.trace, []);
});

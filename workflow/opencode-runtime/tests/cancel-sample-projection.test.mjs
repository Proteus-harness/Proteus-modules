import test from "node:test";
import assert from "node:assert/strict";
import { setImmediate as yieldIO } from "node:timers/promises";
import { estimateContext } from "@opencode/core/session/compaction";
import { canonical } from "../../../components/module-runtime-js/canonical.mjs";
import { message, reply } from "../../../tests/fixtures/workflow-model.mjs";
import { nativeContext } from "../context-projection.mjs";
import { createBrokerWorkflowExport } from "../workflow.mjs";

const binding = { slot: "workflow", module_id: "opencode_loop", contract_version: "v1",
    composition: "select_one", module_config: {} };
const runtime = { model_ref: { provider: "opencode-go", model: "deepseek-v4.1-flash" },
    max_input_tokens: 1_000_000, instructions: [], reasoning: { effort: "high" } };

function instrument(rows, controller, stopPass) {
    let indexed = 0, projected = 0;
    const history = rows.map((row, index) => {
        if (index === 0) return row; // Sampling context spreads the first user anchor once.
        let reads = 0;
        return { ...row, get parts() {
            if (++reads === 1 && ++indexed === 1 && stopPass === "index")
                setImmediate(() => controller.abort(new Error("Stop during index")));
            if (reads === 2 && ++projected === 1 && stopPass === "project")
                setImmediate(() => controller.abort(new Error("Stop during project")));
            return row.parts;
        } };
    });
    return { history, visits: () => ({ indexed, projected }) };
}

async function run(history, signal) {
    const methods = [];
    let prepared, sampled;
    const result = await createBrokerWorkflowExport(binding).invoke("run", {
        task: { cwd: "/work", text: "Continue the saved conversation" }, runtime, history,
    }, {
        signal, async hostCall(method, params) {
            methods.push(method);
            if (method === "host.events.emit") return {};
            if (method === "host.context.build") return { chunks: [
                { source: "fixture", content: "Project notes.", render_mode: "verbatim" },
            ] };
            if (method === "host.tools.select") return { output: { tools: [] } };
            if (method === "host.context.prepare") {
                prepared = params.input;
                return { output: { messages: params.input.messages, changed: false }, target: null };
            }
            if (method === "host.model.stream.start") {
                sampled = { ...params.request };
                return { stream_id: "fixture" };
            }
            if (method === "host.model.stream.next") return { type: "response", response: reply("done") };
            if (method === "host.history.checkpoint") return { revision: null };
            throw new Error("Unexpected host call " + method);
        },
    });
    return { result, methods, prepared, sampled };
}

for (const pass of ["index", "project"]) {
    test(`Stop interrupts OpenCode's long sampling projection during ${pass}`, async t => {
        const controller = new AbortController();
        const rows = Array.from({ length: 50_001 }, (_, i) => message(i % 2 ? "Assistant" : "User", "saved " + i));
        const { history, visits } = instrument(rows, controller, pass);
        const { result, methods } = await run(history, controller.signal);
        await yieldIO();
        const counts = visits();
        t.diagnostic(`${pass} index/projection visits: ${counts.indexed}/${counts.projected}`);
        if (pass === "index") {
            assert.ok(counts.indexed > 0 && counts.indexed <= 2_048);
            assert.equal(counts.projected, 0);
        } else {
            assert.equal(counts.indexed, history.length - 1);
            assert.ok(counts.projected > 0 && counts.projected <= 2_048);
        }
        assert.equal(result.status, "error");
        assert.match(result.failure.message, new RegExp("Stop during " + pass));
        assert.equal(result.failure.history, null);
        assert.ok(!methods.some(method => ["host.context.prepare", "host.model.stream.start", "host.history.checkpoint"].includes(method)));
    });
}

test("yielded estimate keeps the original tool linkage, context row, ordering and canonical history", async () => {
    const rows = Array.from({ length: 4097 }, (_, i) => message(i % 2 ? "Assistant" : "User", "saved " + i));
    const call = { id: "read-1", name: "read", args: { path: "note" } };
    const result = { call_id: call.id, ok: true, output: "read once", error: null, content: [], metadata: null };
    rows.splice(10, 0, canonical("Assistant", { ToolCall: { call } }, "model"));
    rows.splice(-1, 0, canonical("Tool", { ToolResult: { result } }, "tool"));
    const input = structuredClone(rows);
    const observed = await run(rows, new AbortController().signal);
    assert.equal(observed.result.status, "success", JSON.stringify(observed.result.failure));
    assert.equal(observed.result.result.output.text, "done");
    assert.deepEqual(rows, input);
    assert.deepEqual(observed.prepared.messages, input);
    const { sampled } = observed;
    assert.equal(sampled.messages.length, input.length + 1);
    assert.equal(sampled.messages[0].parts[0].payload.Context.chunk.content, "Project notes.");
    assert.deepEqual(sampled.messages.slice(1), input);
    const native = await nativeContext({ ...observed.prepared, token_estimate: null, request: sampled }, sampled.messages);
    assert.deepEqual(native.messages.flatMap(row => (row.content ?? []).filter(part => part.type === "tool"))[0].state.content,
        [{ type: "text", text: "read once" }]);
    assert.equal(observed.prepared.token_estimate, estimateContext(native));
});

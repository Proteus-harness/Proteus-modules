import test from "node:test";
import assert from "node:assert/strict";
import { setImmediate as yieldIO } from "node:timers/promises";
import { message, reply } from "../../../tests/fixtures/workflow-model.mjs";
import { workflow } from "../loop.mjs";

async function runLongHistory(count, stop) {
    const controller = new AbortController(), trace = [];
    let visits = 0;
    const history = Array.from({ length: count }, (_, index) => {
        const row = message(index % 2 ? "Assistant" : "User", "stored " + index);
        return { ...row, get parts() {
            if (++visits === 1 && stop)
                setImmediate(() => controller.abort(new Error("Stopped during saved history projection")));
            return row.parts;
        } };
    });
    const originalIDs = history.map(row => row.id);
    const result = await workflow({
        task: { cwd: "/work", text: "continue" }, history,
        runtime: { instructions: [], model_ref: { provider: "openai_codex", model: "gpt-6.1-sol" }, reasoning: {} },
    }, {
        signal: controller.signal,
        async hostCall(method, params) {
            trace.push(method);
            if (method === "host.context.build") return { chunks: [] };
            if (method === "host.tools.select") return { output: { tools: [] } };
            if (method === "host.context.prepare") {
                assert.deepEqual(params.input.messages.map(row => row.id), originalIDs);
                return { output: { messages: params.input.messages, changed: false }, target: null };
            }
            if (method === "host.model.stream.start") {
                assert.equal(params.request.messages.length, count);
                assert.equal(params.request.messages[0], history[0]);
                assert.equal(params.request.messages.at(-1), history.at(-1));
                return { stream_id: "fixture" };
            }
            if (method === "host.model.stream.next") return { type: "response", response: reply("done") };
            if (method === "host.history.checkpoint") return { revision: null };
            if (method === "host.events.emit") return {};
            throw new Error(method);
        },
    });
    await yieldIO();
    return { result, trace, visits };
}

test("Stop interrupts the first long Pi history projection before the next model call", async t => {
    const count = 50_001;
    const { result, trace, visits } = await runLongHistory(count, true);
    t.diagnostic(`projected ${visits} of ${count} saved rows`);
    assert.ok(visits > 0 && visits <= count / 4, `Stop processed only after ${visits} of ${count} saved rows`);
    assert.equal(result.status, "error");
    assert.match(result.failure.message, /Stopped during saved history projection/);
    assert.equal(result.failure.history, null);
    assert.deepEqual(trace, ["host.events.emit", "host.context.build", "host.events.emit", "host.tools.select"]);
});

test("Pi keeps the same canonical input, model request and reply on both sides of the yield boundary", async () => {
    for (const count of [33, 4097]) {
        const { result, trace, visits } = await runLongHistory(count, false);
        assert.equal(result.status, "success", JSON.stringify(result.failure));
        assert.equal(result.result.output.text, "done");
        assert.equal(visits, count);
        assert.equal(trace.filter(method => method === "host.model.stream.start").length, 1);
    }
});

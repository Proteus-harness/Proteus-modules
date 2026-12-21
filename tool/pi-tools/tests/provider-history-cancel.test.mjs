import { test } from "node:test";
import assert from "node:assert/strict";
import { setImmediate as yieldIO } from "node:timers/promises";
import { requestFor, withModelStream } from "./fixtures/pi-provider.mjs";
import { scriptedPiStream } from "./fixtures/pi-native-stream.mjs";

const historyRows = 4097;
const restored = i => ({ role: i % 2 ? "Assistant" : "User",
    parts: [{ payload: { Text: { text: "Saved notes " + i } } }],
});

test("Pi model observes Stop while projecting a text-only saved conversation", async t => {
    const request = requestFor("cancel-saved-history");
    const controller = new AbortController();
    const visits = new Set();
    request.messages = Array.from({ length: historyRows }, (_, i) => {
        const row = restored(i);
        return { ...row, get parts() {
            if (visits.size === 0) setImmediate(() => controller.abort(new Error("Stop during model history")));
            visits.add(i);
            return row.parts;
        } };
    });
    let samples = 0;
    await withModelStream(model => {
        samples++;
        return answer(model);
    }, async adapter => {
        const stopped = await adapter.invoke("stream", { request, stream: false }, hooks(controller.signal));
        await yieldIO();
        t.diagnostic(`projected rows ${visits.size}/${historyRows}, native sampling calls ${samples}`);
        assert.equal(stopped.event_count, 0);
        assert.equal(stopped.terminal.kind, "stream_error");
        assert.equal(stopped.terminal.failure.kind, "interrupted");
        assert.equal(stopped.terminal.failure.message, "Stop during model history");
        assert.equal(samples, 0);
        assert.ok(visits.size > 0 && visits.size < historyRows);
    });
});

test("uncancelled Pi model projection keeps every row and subsequent invocation succeeds", async () => {
    const request = requestFor("complete-saved-history");
    request.messages = Array.from({ length: historyRows }, (_, i) => restored(i));
    const original = structuredClone(request);
    const samples = [];
    await withModelStream((model, context) => {
        samples.push(context.messages);
        return answer(model);
    }, async adapter => {
        const hooksFor = hooks(new AbortController().signal);
        const run = request => adapter.invoke("stream", { request, stream: false }, hooksFor);
        assert.equal((await run(request)).terminal.kind, "response");
        assert.deepEqual(samples[0].map(row => [row.role, row.content[0].text]),
            request.messages.map(row => [row.role.toLowerCase(), row.parts[0].payload.Text.text]));
        assert.deepEqual(request, original);
        const followUp = { ...request, messages: [restored(0)] };
        assert.equal((await run(followUp)).terminal.kind, "response");
        assert.deepEqual(samples[1], [samples[0][0]]);
    });
});

function hooks(signal) {
    return { signal, hostCall: () => assert.fail("unexpected host callback") };
}

function answer(model) {
    return scriptedPiStream(async function* () {}, () => ({
        role: "assistant", model: model.id, stopReason: "stop",
        content: [{ type: "text", text: "Done" }],
        usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    }));
}

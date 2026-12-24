import { test } from "node:test";
import assert from "node:assert/strict";
import { createAssistantMessageEventStream } from "../node_modules/@earendil-works/pi-ai/dist/utils/event-stream.js";
import { model, requestFor, withModelStream } from "./fixtures/pi-provider.mjs";

const request = requestFor("delivery-fixture");
const answer = {
    role: "assistant", provider: model.provider, api: model.api, model: model.id, timestamp: 0,
    content: [{ type: "text", text: "delivered" }], stopReason: "stop",
    usage: { input: 10, output: 2, cacheRead: 0, cacheWrite: 0, totalTokens: 12 },
};

function producer() {
    const stream = createAssistantMessageEventStream();
    let signal;
    let canceled = 0;
    let produced = 0;
    return {
        start(_model, _context, options) {
            signal = options.signal;
            signal.addEventListener("abort", () => {
                canceled++;
                stream.push({ type: "error", reason: "aborted", error: { ...answer, stopReason: "aborted" } });
                stream.end();
            }, { once: true });
            stream.push({ type: "start", partial: answer });
            this.push("first");
            return stream;
        },
        push(delta) {
            if (signal.aborted) return;
            produced++;
            stream.push({ type: "text_delta", contentIndex: 0, delta, partial: answer });
        },
        complete() {
            stream.push({ type: "done", reason: "stop", message: answer });
            stream.end();
        },
        stop() { stream.end(answer); },
        get signals() { return { produced, canceled, reason: signal.reason }; },
    };
}

test("a rejected host delivery stops the unfinished Pi producer without canceling the caller", async () => {
    const source = producer(), caller = new AbortController(), frames = [];
    try {
        await withModelStream(source.start.bind(source), async adapter => {
            const response = await adapter.invoke("stream", { request, stream: true }, {
                signal: caller.signal,
                async hostCall(method, frame) {
                    assert.equal(method, "host.model.emit");
                    frames.push(frame.sequence);
                    if (frames.length === 1) source.push("second");
                    else throw new Error("local event receiver closed");
                },
            });
            assert.deepEqual(frames, [0, 1]);
            assert.equal(response.event_count, 1);
            assert.equal(response.terminal.kind, "stream_error");
            assert.equal(response.terminal.failure.kind, "other");
            assert.equal(response.terminal.failure.message, "local event receiver closed");
            assert.equal(caller.signal.aborted, false);
            source.push("would otherwise accumulate after terminal");
            assert.deepEqual([source.signals.canceled, source.signals.produced], [1, 2]);
        });
    } finally {
        source.stop();
    }
});

test("normal terminal provider output is still accepted without cancellation", async () => {
    const source = producer(), caller = new AbortController();
    await withModelStream(source.start.bind(source), async adapter => {
        const response = await adapter.invoke("stream", { request, stream: true }, {
            signal: caller.signal,
            async hostCall() { source.complete(); },
        });
        assert.equal(response.event_count, 1);
        assert.equal(response.terminal.kind, "response");
        assert.equal(source.signals.canceled, 0);
        assert.equal(caller.signal.aborted, false);
    });
});

test("caller cancellation reaches Pi and stays typed as interruption", async () => {
    const source = producer(), caller = new AbortController();
    const reason = new Error("test caller stopped");
    await withModelStream(source.start.bind(source), async adapter => {
        const response = await adapter.invoke("stream", { request, stream: true }, {
            signal: caller.signal,
            async hostCall() { caller.abort(reason); },
        });
        assert.equal(response.event_count, 1);
        assert.equal(response.terminal.kind, "stream_error");
        assert.equal(response.terminal.failure.kind, "interrupted");
        assert.equal(source.signals.canceled, 1);
        assert.equal(source.signals.reason, reason);
    });
});

test("Pi does not forward native deltas already buffered when the caller stops", async t => {
    const caller = new AbortController(), frames = [];
    const reason = new Error("Stop with queued Pi frames");
    let pulled = 0, closed = false, readTerminal = false;
    const native = {
        async *[Symbol.asyncIterator]() {
            try {
                yield { type: "start", partial: answer };
                for (const delta of ["first", "buffered one", "buffered two"]) {
                    pulled++;
                    yield { type: "text_delta", contentIndex: 0, delta, partial: answer };
                }
            } finally {
                closed = true;
            }
        },
        async result() { readTerminal = true; return answer; },
    };
    // Simulate frames already queued before the SDK receives its abort signal.
    await withModelStream(() => native, async adapter => {
        const response = await adapter.invoke("stream", { request, stream: true }, {
            signal: caller.signal,
            async hostCall(method, frame) {
                assert.equal(method, "host.model.emit");
                frames.push(frame.sequence);
                if (frames.length === 1) caller.abort(reason);
            },
        });
        t.diagnostic(`host frame count after Stop: ${frames.length}; native frames pulled: ${pulled}`);
        assert.deepEqual(frames, [0]);
        assert.equal(response.event_count, 1);
        assert.equal(response.terminal.kind, "stream_error");
        assert.equal(response.terminal.failure.kind, "interrupted");
        assert.equal(response.terminal.failure.message, reason.message);
        assert.equal(pulled, 2);
        assert.equal(closed, true);
        assert.equal(readTerminal, false);
    });
});

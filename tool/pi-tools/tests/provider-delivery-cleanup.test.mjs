import test from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { setTimeout as sleep } from "node:timers/promises";
import undici from "../node_modules/undici/index.js";
import { streamSimple } from "../node_modules/@earendil-works/pi-ai/dist/api/openai-completions.js";
import { requestFor, withModelStream } from "./fixtures/pi-provider.mjs";

test("Pi closes its upstream stream when an ordinary host delivery fails", { timeout: 5000 }, async t => {
    let upstream, requests = 0;
    const closed = Promise.withResolvers();
    const chunk = text => "data: " + JSON.stringify({
        id: "fixture", choices: [{ index: 0, delta: { content: text }, finish_reason: null }],
    }) + "\n\n";
    const server = createServer((req, res) => {
        requests++;
        req.resume();
        upstream = res;
        res.on("close", () => closed.resolve(true));
        res.writeHead(200, { "content-type": "text/event-stream" });
        res.write(chunk("Accepted."));
        res.write(chunk("Not accepted."));
        // The provider is still generating and has not sent a terminal frame.
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const { port } = server.address();
    const agent = new undici.Agent();
    const parent = new AbortController();
    const sequences = [];
    try {
        const result = await withModelStream((model, context, options) =>
            streamSimple({ ...model, baseUrl: `http://127.0.0.1:${port}/v1` }, context, {
                ...options, apiKey: "synthetic",
                fetch: (url, init) => undici.fetch(url, { ...init, dispatcher: agent }),
            }), adapter => adapter.invoke("stream", { request: requestFor("delivery-rejected"), stream: true }, {
                signal: parent.signal,
                async hostCall(method, frame) {
                    assert.equal(method, "host.model.emit");
                    sequences.push(frame.sequence);
                    if (frame.sequence === 1) throw new Error("Host cannot accept this frame");
                },
            }));
        const stopped = await Promise.race([closed.promise, sleep(750, false, { ref: false })]);
        t.diagnostic(`native provider closed before terminal: ${stopped}; callbacks: ${sequences}`);
        assert.equal(requests, 1);
        assert.deepEqual(sequences, [0, 1]);
        assert.equal(result.event_count, 1);
        assert.equal(result.terminal.kind, "stream_error");
        assert.equal(result.terminal.failure.kind, "other");
        assert.equal(result.terminal.failure.message, "Host cannot accept this frame");
        assert.deepEqual(result.terminal.failure.completed_messages, []);
        assert.equal(parent.signal.aborted, false);
        assert.equal(stopped, true, "a rejected host callback must release its still-running provider");
    } finally {
        // Clean up the baseline that left the producer open.
        upstream?.destroy();
        const serverClosed = once(server, "close");
        server.close();
        await agent.destroy();
        await serverClosed;
    }
});

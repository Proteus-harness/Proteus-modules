import { test } from "node:test";
import assert from "node:assert/strict";
import { streamSimple } from "../node_modules/@earendil-works/pi-ai/dist/api/openai-completions.js";
import { modelFailure } from "../../../model/pi-provider/adapter.mjs";
import { model, requestFor, withModelStream } from "./fixtures/pi-provider.mjs";

for (const [finishReason, expectedKind] of [["network_error", "stream_disconnected"], ["content_filter", "other"]]) {
    test("Pi native terminal reason " + finishReason + " keeps its retry classification", async () => {
        const sse = [
            { id: "one", choices: [{ index: 0, delta: { content: "partial" }, finish_reason: null }] },
            { id: "one", choices: [{ index: 0, delta: {}, finish_reason: finishReason }] },
        ].map(frame => "data: " + JSON.stringify(frame) + "\n\n").join("") + "data: [DONE]\n\n";
        let fetches = 0;
        await withModelStream((_model, _context, options) =>
            streamSimple(model, { messages: [] }, {
                ...options,
                apiKey: "synthetic",
                fetch: async () => {
                    fetches++;
                    return new Response(sse, { headers: { "content-type": "text/event-stream" } });
                },
            }), async adapter => {
            const reply = await adapter.invoke("stream", { request: requestFor("session"), stream: true }, {
                signal: new AbortController().signal,
                hostCall: async () => {},
            });
            assert.equal(reply.event_count, 1);
            assert.equal(reply.terminal.kind, "stream_error");
            assert.equal(reply.terminal.failure.kind, expectedKind);
            assert.equal(reply.terminal.failure.message, "Provider finish_reason: " + finishReason);
            assert.deepEqual(reply.terminal.failure.completed_messages, []);
        });
        assert.equal(fetches, 1, "retry scheduling stays outside the adapter");
    });
}

test("unrelated diagnostics are not mapped to the native transport sentinel", () => {
    assert.equal(modelFailure(new Error("Provider finish_reason: network_error"), { started: true }).kind, "other");
    for (const [api, errorMessage] of [
        ["openai-completions", "GO limit: Provider finish_reason: network_error"],
        ["anthropic-messages", "Provider finish_reason: network_error"],
    ]) {
        const result = modelFailure(null, { started: true, nativeMessage: { api, stopReason: "error", errorMessage } });
        assert.equal(result.kind, "other");
    }
});

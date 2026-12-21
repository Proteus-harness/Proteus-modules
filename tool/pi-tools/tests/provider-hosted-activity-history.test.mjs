import { test } from "node:test";
import assert from "node:assert/strict";
import { model, requestFor, withModelStream } from "./fixtures/pi-provider.mjs";
import { scriptedPiStream } from "./fixtures/pi-native-stream.mjs";

test("Pi's provider request omits empty records of terminal hosted search", async () => {
    const row = (role, payload) => ({ role, parts: [{ payload }] });
    const messages = [
        row("Assistant", { HostedToolActivity: { activity: { kind: "file_search", id: "s",
            status: { state: "completed" }, queries: [], results: [{ text: "never send this" }] } } }),
        row("Assistant", { Text: { text: "Cited answer." } }),
        row("User", { Text: { text: "Continue" } }),
    ];
    const checked = structuredClone(messages);
    let history;
    await withModelStream((_, input) => {
        history = input.messages;
        return scriptedPiStream(async function* () {}, () => ({
            role: "assistant", provider: model.provider, api: model.api, model: model.id, timestamp: 0,
            content: [{ type: "text", text: "OK" }], stopReason: "stop",
            usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0 },
        }));
    }, async adapter => {
        const actual = await adapter.invoke("stream", { request: { ...requestFor("fixture"), messages }, stream: false },
            { signal: new AbortController().signal, hostCall: async () => {} });
        assert.equal(actual.terminal.kind, "response");
    });
    assert.deepEqual(history.filter(row => row.role === "assistant").map(row => row.content),
        [[{ type: "text", text: "Cited answer." }]]);
    assert.doesNotMatch(JSON.stringify(history), /never send this/);
    assert.deepEqual(messages, checked);
});

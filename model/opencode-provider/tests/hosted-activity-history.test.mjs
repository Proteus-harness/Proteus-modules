import { test } from "node:test";
import assert from "node:assert/strict";
import { toNativeRequest } from "../messages.mjs";
import { nativeContext } from "../../../workflow/opencode-runtime/context-projection.mjs";
import { piMessages } from "../../../components/pi-runtime-js/messages.mjs";
import { LanguageModel } from "../../../workflow/opencode-runtime/node_modules/@opencode/ai/dist/index.js";

const model = LanguageModel.make({ id: "fixture", provider: "fixture",
    route: { id: "fixture", providerMetadataKey: "fixture" } });
const pi = { id: "fixture", provider: "fixture", api: "fixture" };
const row = (id, role, payloads) => ({ id, role, metadata: null, parts: payloads.map(payload => ({ payload })) });
function search(kind, state, info = {}) {
    return { HostedToolActivity: { activity: { kind, status: { state }, id: "search-id", ...info } } };
}
const history = [
    row("ws", "Assistant", [search("web_search", "completed", { action: { type: "open_page", url: "https://example.invalid/no-fetch" } })]),
    row("fs", "Assistant", [search("file_search", "failed", { queries: ["private"], results: [{ text: "never send this" }] })]),
    row("answer", "Assistant", [{ Text: { text: "Cited answer." } }, { Citation: { citation: { type: "url", title: "Source", url: "https://example.invalid/no-fetch" } } }]),
    row("next", "User", [{ Text: { text: "Continue" } }]),
];
const request = { model: { provider: "fixture", model: "fixture" }, instructions: [], tools: [],
    response_format: "Text", tool_choice: "None", limits: {}, sampling: {}, cache: {} };
const native = messages => toNativeRequest({ ...request, messages }, model);

test("OpenCode provider resumes after hosted observations without replaying them or their data", async () => {
    const before = structuredClone(history);
    const result = await native(history);
    assert.deepEqual(result.messages.map(m => m.id), ["answer", "next"]);
    assert.match(JSON.stringify(result.messages), /Cited answer/);
    assert.doesNotMatch(JSON.stringify(result), /never send this|search-id|example\.invalid/);
    assert.deepEqual(history, before);
});

test("local Pi and compaction history retain observation-only row positions with no content", async () => {
    const before = structuredClone(history);
    const piRows = piMessages(history, pi);
    assert.equal(piRows.length, 4);
    assert.deepEqual(piRows[0].content, []);
    assert.deepEqual(piRows[1].content, []);
    const projected = (await nativeContext({ request }, history)).messages;
    assert.deepEqual(projected.map(m => m.id), history.map(m => m.id));
    assert.deepEqual(projected[0].content, []);
    assert.deepEqual(projected[1].content, []);
    assert.doesNotMatch(JSON.stringify(projected), /never send this|search-id|example\.invalid/);
    assert.deepEqual(history, before);
});

test("unknown, active, malformed and notice-shaped user data are not silently accepted", async () => {
    for (const rowInput of [
        row("active", "Assistant", [search("web_search", "searching", { action: { type: "search", queries: [], sources: [] } })]),
        row("unknown", "Assistant", [search("future", "completed")]),
        row("bad", "Assistant", [search("file_search", "completed", { id: "" })]),
        row("user", "User", [search("file_search", "completed")]),
    ]) {
        assert.throws(() => piMessages([rowInput], pi), /Unsupported Pi/);
        await assert.rejects(native([rowInput]), /Unsupported canonical/);
        await assert.rejects(nativeContext({ request }, [rowInput]), /Unsupported/);
    }
});

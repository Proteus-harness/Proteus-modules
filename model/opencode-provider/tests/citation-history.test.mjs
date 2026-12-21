import { test } from "node:test";
import assert from "node:assert/strict";
import { toNativeRequest } from "../messages.mjs";
import { piModelProjector, piMessages } from "../../../components/pi-runtime-js/messages.mjs";
import { nativeContext, textParts } from "../../../workflow/opencode-runtime/context-projection.mjs";
import { LanguageModel } from "../../../workflow/opencode-runtime/node_modules/@opencode/ai/dist/index.js";

const model = LanguageModel.make({ id: "fixture", provider: "fixture",
    route: { id: "fixture", providerMetadataKey: "fixture" } });
const pi = { id: "fixture", provider: "fixture", api: "fixture" };
const response = {
    id: "cited", role: "Assistant", metadata: null,
    parts: [
        { part_id: "a", payload: { Text: { text: "Answer with source." } } },
        { part_id: "c", payload: { Citation: { citation: { type: "url", start_index: 0, end_index: 5,
            title: "Source", url: "https://example.invalid/article" } } } },
        { part_id: "b", payload: { Text: { text: "Follow-on." } } },
    ],
};
const request = { model: { provider: "fixture", model: "fixture" }, messages: [response],
    instructions: [], tools: [], response_format: "Text", tool_choice: "None", limits: {}, sampling: {}, cache: {} };
const expected = ["Answer with source.", "Follow-on."].map(text => ({ type: "text", text }));

const routes = [
    ["Pi model", async () => piModelProjector(pi)(response).content],
    ["Pi history", async () => piMessages([response], pi)[0].content],
    ["OpenCode model", async () => (await toNativeRequest(request, model)).messages[0].content],
    ["OpenCode context", async () => (await nativeContext({ request }, [response])).messages[0].content],
];
for (const [name, run] of routes) test(name + " replays text without losing its canonical citation", async () => {
    const before = structuredClone(response);
    assert.deepEqual(await run(), expected);
    assert.deepEqual(response, before);
});

test("OpenCode summary text and unrelated unsupported parts remain distinct", () => {
    assert.equal(textParts(response), "Answer with source.\nFollow-on.");
    const invalid = { ...response, role: "User" };
    assert.throws(() => piModelProjector(pi)(invalid), /Unsupported Pi message part/);
    assert.throws(() => textParts(invalid), /Unsupported OpenCode compaction part/);
});


test("citation-only rows have no model content, with chronology retained in local history", async () => {
    const cited = { ...response, parts: [response.parts[1]] };
    assert.deepEqual(piModelProjector(pi)(cited).content, []);
    assert.deepEqual(piMessages([cited], pi)[0].content, []);
    assert.deepEqual((await toNativeRequest({ ...request, messages: [cited] }, model)).messages, []);
    const projected = (await nativeContext({ request }, [cited])).messages;
    assert.equal(projected[0].id, cited.id);
    assert.deepEqual(projected[0].content, []);
});

test("hosted tool activity and unrecognized payloads still fail in the request projections", async () => {
    for (const payload of [{ HostedToolActivity: {} }, { FutureAnnotation: {} }, { Citation: {} }]) {
        const unknown = { ...response, parts: [{ payload }] };
        assert.throws(() => piModelProjector(pi)(unknown), /Unsupported Pi/);
        await assert.rejects(toNativeRequest({ ...request, messages: [unknown] }, model), /Unsupported canonical/);
        await assert.rejects(nativeContext({ request }, [unknown]), /Unsupported assistant/);
    }
});

import { test } from "node:test";
import assert from "node:assert/strict";
import { toNativeRequest } from "../messages.mjs";
import { piModelProjector, piMessages } from "../../../components/pi-runtime-js/messages.mjs";
import { LanguageModel } from "../../../workflow/opencode-runtime/node_modules/@opencode/ai/dist/index.js";

const model = LanguageModel.make({ id: "fixture", provider: "fixture",
    route: { id: "fixture", providerMetadataKey: "fixture" } });
const pi = { id: "fixture", provider: "fixture", api: "fixture" };
const path = "/unavailable-proteus-fixture/src/файл 🦀.rs";
function row(file) {
    return { id: "row", role: "User", metadata: null,
        parts: [{ payload: { FileRef: file } }] };
}
function native(messages) {
    return toNativeRequest({ messages, instructions: [], tools: [], response_format: "Text",
        tool_choice: "None", limits: {}, sampling: {}, cache: {} }, model);
}

const cases = [
    ["omitted body", { path }, "File reference: " + path + "\n"],
    ["null body", { path, content: null }, "File reference: " + path + "\n"],
    ["explicit empty body", { path, content: "" }, ""],
    ["embedded body including whitespace", { path, content: " line one\r\nстрока два\n" }, " line one\r\nстрока два\n"],
];

const projectors = [
    ["Pi model", async message => piModelProjector(pi)(message).content],
    ["Pi history", async message => piMessages([message], pi)[0].content],
    ["OpenCode model", async message => {
        const content = (await native([message])).messages[0].content;
        return Array.isArray(content) ? content : [content];
    }],
];
for (const [route, project] of projectors) {
    for (const [name, file, expected] of cases) {
        test(route + ": file ref " + name + " needs no file access", async () => {
            const message = row(file);
            const keep = structuredClone(message);
            assert.deepEqual(await project(message), [{ type: "text", text: expected }]);
            assert.deepEqual(message, keep);
        });
    }
    test(route + ": a ref without a path or embedded text is rejected", async () => {
        await assert.rejects(project(row({ path: null, content: null })), /Unsupported/);
    });
}

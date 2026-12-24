import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import { toNativeRequest } from "../messages.mjs";
import { LanguageModel } from "../../../workflow/opencode-runtime/node_modules/@opencode/ai/dist/index.js";

const model = LanguageModel.make({ id: "gemini-fixture", provider: "google",
    route: { id: "gemini", providerMetadataKey: "google" } });
const part = payload => ({ payload });
let next = 0;
const row = (role, parts, name = null) => ({ id: "row-" + next++, role, parts, name, metadata: null });
const text = value => part({ Text: { text: value } });
const call = (id, name) => part({ ToolCall: { call: { id, name, args: {}, surface: "function" } } });
const result = (id, label) => part({ ToolResult: { result: { call_id: id, ok: true, output: label, content: [] } } });
async function results(messages) {
    const cached = structuredClone(messages);
    const projected = await toNativeRequest({ messages, instructions: [], tools: [], response_format: "Text",
        tool_choice: "None", limits: {}, sampling: {}, cache: {} }, model, { modelInfo: { providerID: "google" } });
    assert.deepEqual(messages, cached);
    return projected.messages.flatMap(message => message.role === "tool" ? message.content : [])
        .filter(part => part.type === "tool-result")
        .map(part => [part.id, part.name, part.result.value[0].text]);
}

test("results belong to the preceding tool when one call id is reused in later turns", async () => {
    const id = "shared-call";
    const messages = [
        row("User", [text("Inspect"), text("then search")]),
        row("Assistant", [text("Read first"), call(id, "read")]),
        row("Tool", [result(id, "first output")]),
        row("User", [text("Search next")]),
        row("Assistant", [call(id, "grep")]),
        row("Tool", [result(id, "second output")]),
        row("User", [text("Read again")]),
        row("Assistant", [call(id, "read")]),
        row("Tool", [result(id, "third output")]),
    ];
    assert.deepEqual(await results(messages), [
        [id, "read", "first output"], [id, "grep", "second output"], [id, "read", "third output"],
    ]);
});

test("a future match, explicit row name and ordinary unambiguous call keep their old projection", async () => {
    assert.deepEqual(await results([
        row("Tool", [result("future", "retained")]),
        row("Assistant", [call("future", "read")]),
        row("Tool", [result("row", "retained")], "list"),
        row("Assistant", [call("ordinary", "grep")]),
        row("Tool", [result("ordinary", "retained")]),
    ]), [
        ["future", "read", "retained"], ["row", "list", "retained"], ["ordinary", "grep", "retained"],
    ]);
});


test("call/result order within one row also owns the name and retains a future-only fallback", async () => {
    assert.deepEqual(await results([
        row("Tool", [result("same", "future"), call("same", "read"), result("same", "after read"),
            call("same", "grep"), result("same", "after grep")]),
    ]), [
        ["same", "grep", "future"], ["same", "read", "after read"], ["same", "grep", "after grep"],
    ]);
});

test("whole-history call shape is still checked before reading an image", async () => {
    const read = fs.readFile;
    let reads = 0;
    fs.readFile = async () => { reads++; throw new Error("unexpected probe"); };
    syncBuiltinESMExports();
    try {
        const messages = [
            row("User", [part({ Image: { image: { path: "/no-real-proteus-fixture", mime_type: "image/png" } } })]),
            row("Assistant", [part({ ToolCall: { call: null } })]),
        ];
        await assert.rejects(results(messages), /Cannot read properties of null.*id/);
        assert.equal(reads, 0);
    } finally {
        fs.readFile = read;
        syncBuiltinESMExports();
    }
});

test("reused call names do not cause a third pass over a stable long suffix", async t => {
    const id = "reused";
    let suffixReads = 0;
    const suffixCount = 50_000;
    const stable = [text("unrelated saved turn")];
    stable[Symbol.iterator] = function () { suffixReads++; return Array.prototype.values.call(this); };
    const trailing = row("User", stable);
    const messages = [
        row("Assistant", [call(id, "read")]),
        row("Tool", [result(id, "read output")]),
        row("Assistant", [call(id, "grep")]),
        row("Tool", [result(id, "grep output")]),
        ...Array(suffixCount).fill(trailing),
        row("Assistant", [call(id, "grep")]),
        row("Tool", [result(id, "late grep output")]),
    ];
    const projected = await toNativeRequest({ messages, instructions: [], tools: [],
        response_format: "Text", tool_choice: "None", limits: {}, sampling: {}, cache: {} }, model);
    assert.deepEqual(projected.messages.filter(message => message.role === "tool")
        .flatMap(message => message.content).filter(part => part.type === "tool-result").map(part => part.name), ["read", "grep", "grep"]);
    t.diagnostic("stable suffix row visits=" + suffixReads);
    assert.equal(suffixReads, suffixCount); // the initial index still sees every row
});

import { test } from "node:test";
import assert from "node:assert/strict";
import { nativeContext } from "../context-projection.mjs";

const part = payload => ({ payload });
let serial = 0;
const row = (role, parts) => ({ id: "row-" + serial++, role, parts, metadata: null });
const say = text => row("User", [part({ Text: { text } })]);
const call = (id, path) => row("Assistant", [
    part({ Text: { text: "Reading" } }),
    part({ ToolCall: { call: { id, name: "read", args: { path } } } }),
]);
const result = (id, output, error = null) => row("Tool", [
    part({ ToolResult: { result: { call_id: id, output, ok: error == null, error, content: [] } } }),
]);

async function states(messages, injected) {
    const before = structuredClone(messages);
    const request = { model: { provider: "fixture", model: "fixture" }, instructions: [], tools: [] };
    const projected = await nativeContext({ request }, messages, {}, injected);
    assert.deepEqual(messages, before);
    return projected.messages.flatMap(message => message.type === "assistant"
        ? message.content.filter(part => part.type === "tool").map(part => part.state)
        : []);
}

test("completed calls retain their own latest result and a reused pending call stays pending", async () => {
    const history = [
        say("Read the old version"), call("same", "old.txt"),
        result("same", "old intermediate"), result("same", "old final"),
        say("Read the new version"), call("same", "new.txt"),
        result("same", "permission status", "could not open"),
        say("Read another file"), call("same", "pending.txt"),
    ];
    const injected = { anchor: 4, msg: say("Sampling context does not move an occurrence") };
    const projected = await states(history, injected);
    assert.deepEqual(projected, [
        { status: "completed", input: { path: "old.txt" }, content: [{ type: "text", text: "old final" }] },
        { status: "error", input: { path: "new.txt" }, content: [{ type: "text", text: "permission status" }],
            error: { message: "could not open" } },
        { status: "pending", input: { path: "pending.txt" } },
    ]);
});

test("an orphaned earlier result is not the result of a later reused id", async () => {
    assert.deepEqual(await states([
        say("Older call is outside the retained history"), result("same", "old orphan"),
        call("same", "read.txt"),
    ]), [{ status: "pending", input: { path: "read.txt" } }]);
});

test("ordinary parallel distinct calls retain each output despite result order", async () => {
    const calls = row("Assistant", [call("a", "a").parts[1], call("b", "b").parts[1]]);
    const actual = await states([calls, result("b", "B"), result("a", "A")]);
    assert.deepEqual(actual.map(s => [s.input.path, s.content[0].text]), [["a", "A"], ["b", "B"]]);
});

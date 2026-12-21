import { test } from "node:test";
import assert from "node:assert/strict";
import { canonicalAnswer } from "../../../model/pi-provider/response.mjs";
import { piMessage, piMessages, piModelProjector } from "../../../components/pi-runtime-js/messages.mjs";

test("canonical content owns the text and arguments while Pi provider signatures round-trip", () => {
    const original = {
        role: "assistant",
        provider: "opencode-go",
        model: "deepseek-v4.1-flash",
        api: "openai-completions",
        stopReason: "toolUse",
        timestamp: 1,
        responseId: "resp",
        endTurn: false,
        usage: { input: 8, cacheRead: 2, cacheWrite: 0, output: 12, reasoning: 4, totalTokens: 22 },
        content: [
            { type: "thinking", thinking: "a thought", thinkingSignature: "signature", redacted: true },
            { type: "text", text: "a very long reply", textSignature: "phase" },
            {
                type: "toolCall",
                id: "one",
                name: "edit",
                arguments: { path: "test.py", code: "new implementation" },
                thoughtSignature: "call-sig",
            },
        ],
    };
    const response = canonicalAnswer(original, "message");
    const [message] = response.messages;
    const metadata = JSON.stringify(message.metadata);
    assert.ok(!metadata.includes("new implementation"));
    assert.ok(!metadata.includes("a thought"));
    assert.deepEqual(message.metadata.pi_native.parts[0], {});
    assert.deepEqual(message.parts[0].payload.Opaque.data, original.content[0]);
    assert.notEqual(message.parts[0].payload.Opaque.data, original.content[0]);
    assert.equal(response.end_turn, false);
    assert.deepEqual(piMessages([message], {})[0], original);
    // Accept records from the first release without treating their visible
    // payload as more authoritative than the Core message.
    message.metadata.pi_native = structuredClone(original);
    message.parts[1].payload.Text.text = "updated";
    assert.equal(piMessages([message], {})[0].content[1].text, "updated");
});

test("local Pi user images bind to emitted blocks, not source offsets", () => {
    const payloads = [
        { Opaque: { format: "unrelated", data: {} } },
        { Image: { image: { path: "first.png", mime_type: "image/png" } } },
        { Text: { text: "caption" } },
        { Image: { image: { data: "AQ==", mime_type: "image/png" } } },
        { Image: { image: { path: "second.png", mime_type: "image/png" } } },
    ];
    const parts = payloads.map(payload => ({ payload }));
    const files = [];
    const row = piMessage({ role: "User", parts }, {}, new Map(), (block, path) => files.push([block, path]));
    assert.deepEqual(files.map(([,path]) => path), ["first.png", "second.png"]);
    assert.equal(files[0][0], row.content[0]);
    assert.equal(files[1][0], row.content[3]);
    assert.deepEqual(row.content[1], { type: "text", text: "caption" });
    assert.equal(row.content[2].data, "AQ==");
});

test("only the model indexes calls after the first result in a row", () => {
    const call = name => ({ payload: { ToolCall: { call: { id: "x", name, args: {} } } } });
    const result = { payload: { ToolResult: { result: { call_id: "x", ok: true, content: [] } } } };
    const row = (...parts) => ({ role: "Tool", name: "fallback", parts });
    const messages = [row(call("before"), result, call("after")), row(result),
        row(call("prefix"), result, call(null)), row(result)];
    const project = piModelProjector({});
    assert.deepEqual(messages.map(m => project(m).toolName), ["after", "after", "prefix", "fallback"]);
    assert.deepEqual(piMessages(messages, {}).map(m => m.toolName), ["before", "before", "prefix", "prefix"]);
    assert.equal(piModelProjector({})(row(result)).toolName, "fallback");
});

test("Pi model history examines each canonical part only once without dropping later tool names", () => {
    let visits = 0;
    const part = payload => ({ get payload() { visits++; return payload; } });
    const user = { role: "User", parts: [part({ Text: { text: "inspect" } })] };
    const tool = (id, name) => part({ ToolCall: { call: { id, name, args: {} } } });
    const result = id => part({ ToolResult: { result: { call_id: id, ok: true, output: "ok", content: [] } } });
    const row = (...parts) => ({ role: "Tool", name: "fallback", parts });
    const messages = [user, { role: "Assistant", parts: [tool("earlier", "read")] },
        row(tool("same", "prefix"), result("same"), tool("same", null), tool("later", "grep")),
        row(result("earlier")), row(result("later"))];
    const project = piModelProjector({});
    const projected = messages.map(message => project(message));
    assert.equal(projected[0].content[0].text, "inspect");
    assert.deepEqual(projected.slice(2).map(message => message.toolName), ["prefix", "read", "grep"]);
    assert.equal(visits, messages.reduce((count, message) => count + message.parts.length, 0));
});

import { test } from "node:test";
import assert from "node:assert/strict";
import { streamSimple } from "../node_modules/@earendil-works/pi-ai/dist/api/openai-completions.js";
import { resolveModel } from "../../../workflow/pi-runtime/upstream.mjs";
import { piMessages } from "../../../components/pi-runtime-js/messages.mjs";
import { model, requestFor, withModelStream } from "./fixtures/pi-provider.mjs";

const request = requestFor("fixture");

function invoke(produce, stream = true, selectedModel = model, selectedRequest = request, accept) {
    return withModelStream(produce, async adapter => {
        const frames = [];
        const result = await adapter.invoke("stream", { request: selectedRequest, stream }, {
            signal: new AbortController().signal,
            hostCall: async (method, frame) => {
                assert.equal(method, "host.model.emit");
                await accept?.(frame);
                frames.push(frame);
            },
        });
        return { frames, result };
    }, selectedModel);
}

test("Pi rejects native compaction before sampling the model", async () => {
    let calls = 0;
    const { frames, result } = await invoke(() => { calls++; throw Error("unexpected sample"); }, true, model,
        { ...request, operation: "Compact" });
    assert.equal(calls, 0);
    assert.deepEqual(frames, []);
    assert.equal(result.terminal.failure.kind, "other");
    assert.match(result.terminal.failure.message, /does not support native model compaction/);
});

test("pinned Pi reasoning_content reaches the model stream once and survives the terminal response", async () => {
    let fetches = 0;
    const chunks = [
        { choices: [{ delta: { reasoning_content: "Проверю " }, finish_reason: null }] },
        { choices: [{ delta: { reasoning_content: "условие.", reasoning: "duplicate", content: "Ответ." }, finish_reason: null }] },
        { choices: [{ delta: {}, finish_reason: "stop" }], usage: { prompt_tokens: 8, completion_tokens: 12, total_tokens: 20 } },
    ];
    const produce = (model, context, options) => streamSimple(model, context, {
        ...options,
        apiKey: "synthetic",
        fetch: async () => {
            fetches++;
            return new Response(chunks.map(chunk => "data: " + JSON.stringify({ id: "fixture", ...chunk }) + "\n\n").join("") + "data: [DONE]\n\n", {
                headers: { "content-type": "text/event-stream" },
            });
        },
    });
    for (const streamed of [true, false]) {
        const { frames, result } = await invoke(produce, streamed);
        assert.equal(result.terminal.kind, "response");
        const response = result.terminal.response;
        assert.deepEqual(response.messages[0].parts.map(part => part.payload), [
            { Reasoning: { text: "Проверю условие.", signature: "reasoning_content" } },
            { Text: { text: "Ответ." } },
        ]);
        assert.equal(response.usage.output_tokens, 12);
        if (streamed) {
            assert.deepEqual(frames.map(frame => frame.sequence), [0, 1, 2]);
            assert.deepEqual(frames.map(frame => frame.event), [
                { ReasoningDelta: { message_id: response.messages[0].id, text: "Проверю " } },
                { ReasoningDelta: { message_id: response.messages[0].id, text: "условие." } },
                { TextDelta: { message_id: response.messages[0].id, phase: null, text: "Ответ." } },
            ]);
            assert.equal(result.event_count, 3);
        } else {
            assert.deepEqual(frames, []);
            assert.equal(result.event_count, 0);
        }
    }
    assert.equal(fetches, 2, "each invocation uses only its synthetic provider response");
});

test("redacted thinking and its opaque signature never become visible stream text", async () => {
    const message = {
        role: "assistant", provider: model.provider, api: model.api, model: model.id,
        timestamp: 0, stopReason: "stop",
        usage: { input: 8, output: 12, cacheRead: 0, cacheWrite: 0, totalTokens: 20 },
        content: [
            { type: "thinking", thinking: "[redacted]", thinkingSignature: "opaque-encrypted-payload", redacted: true },
            { type: "text", text: "Ответ." },
        ],
    };
    const { frames, result } = await invoke(() => ({
        async *[Symbol.asyncIterator]() {
            yield { type: "start" };
            yield { type: "thinking_delta", contentIndex: 0, delta: "[redacted]", partial: message };
            yield { type: "thinking_delta", contentIndex: 1, delta: "not thinking", partial: message };
            yield { type: "text_delta", delta: "Ответ." };
        },
        async result() { return message; },
    }));
    assert.equal(result.terminal.kind, "response");
    assert.equal(result.event_count, 1);
    assert.deepEqual(frames.map(frame => Object.keys(frame.event)), [["TextDelta"]]);
    assert.ok(!JSON.stringify(frames).includes("opaque-encrypted-payload"));
    const canonical = result.terminal.response.messages[0];
    assert.deepEqual(canonical.parts[0].payload, {
        Opaque: { format: "pi/thinking", data: message.content[0] },
    });
    assert.ok(canonical.parts.every(part => !part.payload.Reasoning));
    assert.deepEqual(piMessages([canonical], model)[0], message);
    canonical.parts.push({
        part_id: "foreign", provenance: "model", scope: "conversation",
        payload: { Opaque: { format: "unknown/provider", data: { type: "thinking", thinking: "foreign" } } },
    });
    assert.deepEqual(piMessages([canonical], model)[0], message, "unknown opaque data is not Pi content");
});

test("multiple readable thinking blocks stream the same text as the canonical reasoning projection", async () => {
    const message = {
        role: "assistant", provider: model.provider, api: model.api, model: model.id,
        timestamp: 0, stopReason: "stop",
        usage: { input: 8, output: 12, cacheRead: 0, cacheWrite: 0, totalTokens: 20 },
        content: [
            { type: "thinking", thinking: " \tПервое " },
            { type: "thinking", thinking: "[redacted]", thinkingSignature: "opaque", redacted: true },
            { type: "thinking", thinking: "\n\t\u0085" },
            { type: "thinking", thinking: "\nВторое." },
        ],
    };
    const { frames, result } = await invoke(() => ({
        async *[Symbol.asyncIterator]() {
            yield { type: "start" };
            for (const [contentIndex, deltas] of [[0, [" \t", "Первое", " "]], [1, ["[redacted]"]],
                [2, ["\n", "\t\u0085"]], [3, ["\n", "Второе."]]]) {
                for (const delta of deltas)
                    yield { type: "thinking_delta", contentIndex, delta, partial: message };
                yield { type: "thinking_end", contentIndex, partial: message };
            }
        },
        async result() { return message; },
    }));
    assert.equal(result.terminal.kind, "response");
    const canonical = result.terminal.response.messages[0];
    const expected = " \tПервое \n\nВторое.";
    assert.equal([canonical.parts[0].payload.Reasoning.text,
        canonical.parts[3].payload.Reasoning.text].join("\n"), expected);
    assert.equal(frames.map(frame => frame.event.ReasoningDelta.text).join(""), expected);
    assert.deepEqual(frames.map(frame => frame.sequence), [0, 1, 2]);
    assert.equal(result.event_count, 3);
    assert.ok(frames.every(frame => frame.event.ReasoningDelta.message_id === canonical.id));
});

// Reproduce the canonical Core default through Pi's actual Responses encoder.
test("Go Responses omits Core default sampling rejected by GPT", async () => {
    const { streamSimple: responses } = await import("../node_modules/@earendil-works/pi-ai/dist/api/openai-responses.js");
    const gpt = resolveModel({ model: "gpt-5.6-luna" }, "opencode-go");
    let payload;
    const result = await invoke((model, context, options) => responses(model, context, {
        ...options, apiKey: "synthetic",
        fetch: async (_url, init) => {
            payload = JSON.parse(init.body);
            if ("temperature" in payload || "top_p" in payload)
                return new Response(JSON.stringify({ error: { message: "Unsupported sampling parameter" } }), { status: 400 });
            const event = { type: "response.completed", response: { id: "fixture", status: "completed", output: [],
                usage: { input_tokens: 1, output_tokens: 0, total_tokens: 1 } } };
            return new Response("data: " + JSON.stringify(event) + "\n\n", { headers: { "content-type": "text/event-stream" } });
        },
    }), false, gpt, { ...request, model: { provider: "pi_codex", model: gpt.id },
        sampling: { temperature: 0, top_p: 1 } });
    assert.equal(result.result.terminal.kind, "response");
    assert.equal(payload.model, "gpt-5.6-luna");
    assert.ok(!("temperature" in payload));
    assert.ok(!("top_p" in payload));
});

test("ordered Pi text blocks stream the same display text as a reopened answer", async () => {
    const content = [
        { type: "text", text: " A " }, { type: "text", text: "\t\u0085" },
        { type: "thinking", thinking: "idea" }, { type: "text", text: "\nB!" },
    ];
    const message = { role: "assistant", provider: model.provider, api: model.api, model: model.id,
        timestamp: 0, stopReason: "stop", content,
        usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0, totalTokens: 2 } };
    const { frames, result } = await invoke(() => ({
        async *[Symbol.asyncIterator]() {
            for (const [contentIndex, block] of content.entries()) {
                for (const delta of (block.text ?? block.thinking))
                    yield { type: block.type + "_delta", delta, contentIndex, partial: message };
                yield { type: block.type + "_end", contentIndex, partial: message };
            }
        },
        async result() { return message; },
    }));
    assert.equal(result.terminal.kind, "response");
    assert.equal(frames.map(f => f.event.TextDelta?.text ?? "").join(""), " A \n\nB!");
    assert.equal(frames.map(f => f.event.ReasoningDelta?.text ?? "").join(""), "idea");
    assert.deepEqual(result.terminal.response.messages[0].parts.filter(p => p.payload.Text)
        .map(p => p.payload.Text.text), [" A ", "\t\u0085", "\nB!"]);
    assert.deepEqual(frames.map(f => f.sequence), frames.map((_, i) => i));
});

test("Pi separates visible blocks, not indices waiting for text", async () => {
    const { frames, result } = await invoke(() => ({
        async *[Symbol.asyncIterator]() {
            yield { type: "text_delta", contentIndex: 1, delta: " " };
            yield { type: "text_delta", contentIndex: 0, delta: "A" };
            yield { type: "text_delta", contentIndex: 2, delta: "\t" };
            yield { type: "text_end", contentIndex: 2 };
            yield { type: "text_delta", contentIndex: 0, delta: "!" };
            yield { type: "text_delta", contentIndex: 1, delta: "B" };
        },
        async result() {
            return { role: "assistant", provider: model.provider, api: model.api, model: model.id,
                timestamp: 0, stopReason: "stop",
                usage: { input: 1, output: 2, cacheRead: 0, cacheWrite: 0, totalTokens: 3 },
                content: [{ type: "text", text: "A!" }, { type: "text", text: " B" }, { type: "text", text: "\t" }] };
        },
    }));
    assert.equal(result.event_count, 3);
    assert.deepEqual(frames.map(frame => frame.event.TextDelta.text), ["A", "!", "\n B"]);
});

test("Pi counts only acknowledged model events on host rejection", async () => {
    const { frames, result } = await invoke(() => ({
        async *[Symbol.asyncIterator]() {
            yield { type: "start" };
            yield { type: "text_delta", delta: "first" };
            yield { type: "text_delta", delta: "second" };
        },
        async result() { assert.fail("rejected stream must not finish"); },
    }), true, model, request, ({ sequence }) => {
        if (sequence === 1) throw new Error("fixture callback declined");
    });
    assert.equal(result.terminal.kind, "stream_error");
    assert.equal(result.terminal.failure.message, "fixture callback declined");
    assert.deepEqual(frames.map(frame => frame.sequence), [0]);
    assert.equal(result.event_count, frames.length);
});

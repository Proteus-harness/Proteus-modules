import test from "node:test";
import assert from "node:assert/strict";
import { setImmediate as next } from "node:timers/promises";
import { streamSimple } from "../node_modules/@earendil-works/pi-ai/dist/api/openai-responses.js";
import { resolveModel } from "../../../workflow/pi-runtime/model-catalog.mjs";
import { requestFor, withModelStream } from "./fixtures/pi-provider.mjs";
import { scriptedPiStream } from "./fixtures/pi-native-stream.mjs";

const model = resolveModel({ model: "gpt-5.6-luna" }, "opencode-go");
const request = { ...requestFor("fixture"), model: { provider: "pi_codex", model: model.id } };
const add = output_index => ({ type: "response.output_item.added", output_index,
    item: { id: `m-${output_index}`, type: "message", role: "assistant", content: [] } });
const delta = (output_index, text) => ({ type: "response.output_text.delta", output_index, delta: text });
const end = (output_index, text) => ({ type: "response.output_item.done", output_index,
    item: { id: `m-${output_index}`, type: "message", role: "assistant", content: [{ type: "output_text", text }] } });
const early = [
    end(0, "\t\u0085"), add(1), delta(1, " A "), end(1, " A "),
    end(2, "\nБ."), add(3), delta(3, " \t"), end(3, "В. "),
    { type: "response.in_progress", response: { id: "fixture" } },
];
const last = { type: "response.completed", response: { id: "fixture", status: "completed", output: [],
    usage: { input_tokens: 1, output_tokens: 5, total_tokens: 6 } } };
const wire = events => Buffer.from(events.map(event => "data: " + JSON.stringify(event) + "\n\n").join(""));

test("pinned Responses completes an unseen text block before the overall reply finishes", { timeout: 5000 }, async () => {
    for (const stream of [true, false]) {
        const readEarly = Promise.withResolvers(), release = Promise.withResolvers();
        let terminal = false;
        const frames = [];
        const finished = withModelStream((model, context, options) => streamSimple(model, context, {
            ...options, apiKey: "synthetic",
            fetch: async () => new Response(new ReadableStream({
                start(controller) {
                    controller.enqueue(wire(early));
                    release.promise.then(() => { controller.enqueue(wire([last])); controller.close(); });
                },
            }), { headers: { "content-type": "text/event-stream" } }),
            onProviderStreamEvent(event) {
                if (event.type === "response.in_progress") readEarly.resolve();
            },
        }), adapter => adapter.invoke("stream", { request, stream }, {
            signal: new AbortController().signal,
            async hostCall(method, frame) {
                assert.equal(method, "host.model.emit");
                frames.push(frame);
            },
        }), model).then(result => { terminal = true; return result; });
        let beforeFinal;
        try {
            await Promise.race([readEarly.promise, finished.then(result => {
                assert.fail("The scripted response ended before its last frame: " + JSON.stringify(result));
            })]);
            await next();
            assert.equal(terminal, false);
            beforeFinal = frames.map(frame => frame.event.TextDelta?.text);
        } finally {
            release.resolve();
        }
        const result = await finished;
        assert.equal(result.terminal.kind, "response");
        assert.deepEqual(result.terminal.response.messages[0].parts.map(part => part.payload.Text.text),
            ["\t\u0085", " A ", "\nБ.", "В. "]);
        assert.deepEqual(beforeFinal, stream ? [" A ", "\n\nБ.", "\nВ. "] : []);
        assert.deepEqual(frames.map(frame => frame.sequence), stream ? [0, 1, 2] : []);
        assert.equal(result.event_count, frames.length);
    }
});


test("an unseen final block is not appended across interleaved text", async () => {
    const cases = [
        [[["start", 0], ["delta", 0, "A"], ["end", 1, "B"], ["delta", 0, "!"], ["end", 0, "A!"]], ["A", "!"], ["A!", "B"]],
        [[["start", 0], ["start", 1], ["delta", 1, "B"], ["end", 1, "B"], ["end", 0, "A"]], ["B"], ["A", "B"]],
    ];
    for (const [events, expected, final] of cases) {
        const frames = [];
        const message = { role: "assistant", provider: model.provider, api: model.api, model: model.id,
            timestamp: 0, stopReason: "stop", usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0 },
            content: final.map(text => ({ type: "text", text })) };
        const result = await withModelStream(() => scriptedPiStream(async function* () {
            for (const [kind, contentIndex, text] of events)
                yield { type: "text_" + kind, contentIndex, delta: text, content: text };
        }, () => message), adapter => adapter.invoke("stream", { request, stream: true }, {
            signal: new AbortController().signal,
            async hostCall(method, frame) {
                assert.equal(method, "host.model.emit");
                frames.push(frame.event.TextDelta.text);
            },
        }), model);
        assert.deepEqual(frames, expected);
        assert.deepEqual(result.terminal.response.messages[0].parts.map(part => part.payload.Text.text), final);
    }
});

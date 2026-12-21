import test from "node:test";
import assert from "node:assert/strict";
import { setImmediate as next } from "node:timers/promises";
import { streamSimple } from "../node_modules/@earendil-works/pi-ai/dist/api/openai-responses.js";
import { resolveModel } from "../../../workflow/pi-runtime/model-catalog.mjs";
import { requestFor, withModelStream } from "./fixtures/pi-provider.mjs";
import { scriptedPiStream } from "./fixtures/pi-native-stream.mjs";

const model = resolveModel({ model: "gpt-5.6-luna" }, "opencode-go");
const request = { ...requestFor("public-summary"), model: { provider: "pi_codex", model: model.id } };
const event = (type, i, text) => ({ type, output_index: i, item: {
    type: "reasoning", id: "summary-" + i, summary: text === undefined ? [] : [{ type: "summary_text", text }],
} });
const terminal = { type: "response.completed", response: { id: "summary", status: "completed", output: [],
    usage: { input_tokens: 3, output_tokens: 2, total_tokens: 5 } } };
const sse = events => Buffer.from(events.map(value => "data: " + JSON.stringify(value) + "\n\n").join(""));

function invoke(produce, stream, frames) {
    return withModelStream(produce, adapter => adapter.invoke("stream", { request, stream }, {
        signal: new AbortController().signal,
        async hostCall(method, frame) {
            assert.equal(method, "host.model.emit");
            frames.push(frame);
        },
    }), model);
}

test("pinned Responses publishes its readable summary before overall completion even without a delta", { timeout: 5000 }, async t => {
    for (const stream of [true, false]) {
        const parsed = Promise.withResolvers(), release = Promise.withResolvers();
        const frames = [];
        const initial = [
            event("response.output_item.done", 0, "Public summary."),
            event("response.output_item.added", 1),
            { type: "response.reasoning_summary_text.delta", output_index: 1, delta: "Already shown." },
            event("response.output_item.done", 1, "Already shown."),
            { type: "response.in_progress", response: { id: "summary" } },
        ];
        let finished = false;
        const response = invoke((model, context, options) => streamSimple(model, context, {
            ...options, apiKey: "local-fixture-only",
            fetch: async () => new Response(new ReadableStream({
                start(controller) {
                    controller.enqueue(sse(initial));
                    release.promise.then(() => { controller.enqueue(sse([terminal])); controller.close(); });
                },
            }), { headers: { "content-type": "text/event-stream" } }),
            onProviderStreamEvent(item) { if (item.type === "response.in_progress") parsed.resolve(); },
        }), stream, frames).then(result => { finished = true; return result; });
        let beforeTerminal;
        try {
            await Promise.race([parsed.promise,response.then(result=>assert.fail(JSON.stringify(result)))]);
            await next();
            assert.equal(finished,false);
            beforeTerminal = frames.map(frame => frame.event.ReasoningDelta?.text);
        } finally { release.resolve(); }
        const result = await response;
        assert.equal(result.terminal.kind,"response");
        const parts = result.terminal.response.messages[0].parts;
        assert.deepEqual(parts.map(part => part.payload.Reasoning.text), ["Public summary.","Already shown."]);
        t.diagnostic(`responses streamed=${stream}, early reasoning deltas=${beforeTerminal.length}`);
        assert.deepEqual(beforeTerminal, stream ? ["Public summary.","\nAlready shown."] : []);
        assert.equal(result.event_count,stream?2:0);
        assert.deepEqual(frames.map(frame=>frame.sequence),stream?[0,1]:[]);
    }
});

test("completion does not expose redacted thinking or insert a summary across an open reasoning block", async () => {
    const frames = [];
    const content = [
        {type:"thinking",thinking:"First."},
        {type:"thinking",thinking:"Out of order."},
        {type:"thinking",thinking:"Opaque placeholder",thinkingSignature:"fixture-sealed",redacted:true},
        {type:"thinking",thinking:"Last."},
    ];
    const partial={role:"assistant",model:model.id,stopReason:"stop",content,
        usage:{input:1,output:1,cacheRead:0,cacheWrite:0}};
    const result=await invoke(() => scriptedPiStream(async function* () {
        const frame=(type,index,delta)=>({type,contentIndex:index,delta,content:content[index].thinking,partial});
        yield frame("thinking_start",0);
        yield frame("thinking_end",1);
        yield frame("thinking_delta",0,"First.");
        yield frame("thinking_end",0);
        yield frame("thinking_start",2);
        yield frame("thinking_end",2);
        yield frame("thinking_end",3);
    },() => partial),true,frames);
    assert.equal(result.terminal.kind,"response");
    assert.equal(result.terminal.response.messages[0].parts[2].payload.Opaque.format,"pi/thinking");
    assert.deepEqual(frames.map(frame=>frame.event.ReasoningDelta?.text),["First.","\nLast."]);
    assert.ok(!JSON.stringify(frames).includes("fixture-sealed"));
});

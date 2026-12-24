import test from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { NativeResponseCollector } from "../response.mjs";

async function fixtureAdapter(t) {
    // Keep the actual broker adapter, request projector and response
    // collector; no pinned SDK installation or network is needed here.
    const hook = registerHooks({
        resolve(specifier, context, next) {
            let module;
            if (context.parentURL?.endsWith("/opencode-provider/adapter.mjs")) {
                if (specifier.endsWith("/effect/dist/index.js")) module = "export const Effect = {}, Stream = {}";
                else if (specifier.endsWith("/route/client.js")) module = "export const LLMClient = {}";
                else if (specifier.endsWith("/route/executor.js")) module = "export const RequestExecutor = {}";
                else if (specifier === "./runtime.mjs") module = "export const createNativeRuntime = () => { throw Error('fixture runtime missing'); }";
                else if (specifier === "./credentials.mjs") module = "export const createCredentialReader = () => { throw Error('fixture credential missing'); }";
            }
            if (context.parentURL?.endsWith("/opencode-provider/messages.mjs") && specifier.endsWith("/ai/dist/index.js"))
                module = "export const LLM = { request: value => value }, Media = {}";
            if (module) return { url: "data:text/javascript," + encodeURIComponent(module), shortCircuit: true };
            return next(specifier, context);
        },
    });
    t.after(() => hook.deregister());
    return (await import("../adapter.mjs")).modelExport;
}

test("a transport error retires incomplete OpenCode output even while its callback is retained", async t => {
    const modelExport = await fixtureAdapter(t);
    let collector;
    const original = NativeResponseCollector.prototype.accept;
    NativeResponseCollector.prototype.accept = function (...args) {
        collector = this;
        return Reflect.apply(original, this, args);
    };
    t.after(() => { NativeResponseCollector.prototype.accept = original; });

    const retainedText = "native partial Unicode text λ 🧭\n".repeat(40_000);
    const error = Object.assign(new Error("local transport detail"), { reason: { _tag: "Transport" } });
    for (const stream of [true, false]) {
        for (const finished of [false, true]) {
            let transportCallback;
            const instance = modelExport({ slot: "model", module_id: "fixture", contract_version: "v1",
                module_config: { provider: "opencode" } }, {
                credential: async () => "fixture",
                runtime: { resolve: async () => ({ model: {}, modelInfo: {} }) },
                async stream(_, __, accept) {
                    transportCallback = accept;
                    await accept({ type: "text-delta", id: "answer", text: retainedText });
                    if (finished) await accept({ type: "finish", reason: { normalized: "stop" } });
                    throw error;
                },
            });
            const result = await instance.invoke("stream", {
                stream, request: { model: { model: "fixture" }, response_format: "Text",
                    messages: [], instructions: [], tools: [], tool_choice: "None", limits: {},
                    sampling: {}, cache: {}, reasoning: {} },
            }, { signal: new AbortController().signal, hostCall: async () => ({}) });
            assert.equal(result.terminal.kind, "stream_error");
            assert.equal(result.terminal.failure.kind, "stream_disconnected");
            assert.equal(result.terminal.failure.completed_messages.length, Number(finished));
            assert.equal(result.event_count, stream ? (finished ? 3 : 1) : 0);
            if (finished) {
                assert.equal(result.terminal.failure.completed_messages[0].parts[0].payload.Text.text, retainedText);
            }
            const bytes = [...collector.blocks.values()].reduce((n, block) => n + Buffer.byteLength(block.text ?? ""), 0);
            t.diagnostic(`stream=${stream} finished=${finished}: retained unfinished UTF-8 bytes=${bytes}`);
            assert.equal(bytes, 0);
            await assert.rejects(transportCallback({ type: "text-delta", id: "late", text: "ordinary" }),
                finished ? /continued after finish/ : /ended before finish/);
        }
    }
});

for (const mode of ["buffered", "finish-ack", "terminal-only"]) {
    test(`Stop prevents OpenCode from publishing late success: ${mode}`, async t => {
        const modelExport = await fixtureAdapter(t);
        const controller = new AbortController();
        const frames = [];
        const instance = modelExport({ slot: "model", module_id: "fixture", contract_version: "v1",
            module_config: { provider: "opencode" } }, {
            credential: async () => "fixture",
            runtime: { resolve: async () => ({ model: {}, modelInfo: {} }) },
            // Simulate a native response already buffered when Stop arrives.
            async stream(_, _signal, accept) {
                await accept({type: "text-delta", id: "answer", text: "fixture"});
                await accept({type: "finish", reason: {normalized: "stop"}});
                if (mode === "terminal-only") controller.abort();
            },
        });
        const result = await instance.invoke("stream", {
            stream: mode !== "terminal-only",
            request: { model: {model: "fixture"}, response_format: "Text",
                messages: [], instructions: [], tools: [], tool_choice: "None", limits: {},
                sampling: {}, cache: {}, reasoning: {} },
        }, {
            signal: controller.signal,
            async hostCall(method, frame) {
                assert.equal(method, "host.model.emit");
                frames.push(Object.keys(frame.event)[0]);
                const stopAfter = mode === "buffered" ? 1 : 2;
                if (frames.length === stopAfter) controller.abort();
            },
        });
        t.diagnostic(`${mode}: ${frames.join(",")} → ${result.terminal.kind}`);
        const expected = mode === "buffered" ? ["TextDelta"]
            : mode === "finish-ack" ? ["TextDelta", "MessageCompleted"] : [];
        assert.deepEqual(frames, expected);
        assert.equal(result.event_count, expected.length);
        assert.equal(result.terminal.kind, "stream_error");
        assert.equal(result.terminal.failure.kind, "interrupted");
        assert.equal(result.terminal.failure.completed_messages.length, mode === "buffered" ? 0 : 1);
    });
}

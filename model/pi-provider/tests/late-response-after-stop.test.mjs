import test from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { piHistoryProjector, piModelProjector } from "../../../components/pi-runtime-js/messages.mjs";

// Leave the actual export, request projection, transport result handling and
// canonical encoder intact. Only replace the offline SDK/transport boundary.
const hook = registerHooks({
    resolve(specifier, context, next) {
        if (context.parentURL?.endsWith("/pi-provider/adapter.mjs")) {
            let stub;
            if (specifier.endsWith("/model-runtime.js")) stub =
                "export const ModelRuntime = { create: async () => globalThis.fixturePiRuntime }";
            else if (specifier.endsWith("/pi-ai/dist/index.js")) stub =
                "export const createInitialSystemMessage = () => undefined; export const isRetryableAssistantError = () => false";
            else if (specifier.endsWith("/error-body.js")) stub =
                "export const MAX_PROVIDER_ERROR_BODY_CHARS = 4096; export const truncateErrorText = (text,n) => text.slice(0,n)";
            else if (specifier.endsWith("/agent-loop.js")) stub = "export const DEFAULT_AGENT_IDENTITY = 'fixture'";
            else if (specifier.endsWith("/undici/index.js")) stub =
                "export default { setGlobalDispatcher() {}, EnvHttpProxyAgent: class {} }";
            if (stub) return { url: "data:text/javascript," + encodeURIComponent(stub), shortCircuit: true };
        }
        return next(specifier, context);
    },
});
const { modelExport } = await import("../adapter.mjs");
hook.deregister();

test("Pi sampling rejects an otherwise successful terminal reply resolved after Stop", async t => {
    for (const stream of [false, true]) {
        const replyReady = Promise.withResolvers(), enteredResult = Promise.withResolvers();
        const controller = new AbortController(), stop = new Error("turn stopped");
        let canonicalReads = 0;
        const assistant = { role: "assistant", stopReason: "stop", model: "fixture",
            usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0 },
            get content() { canonicalReads++; return [{ type: "text", text: "late response" }]; } };
        globalThis.fixturePiRuntime = { getModel: () => ({ maxTokens: 20 }),
            streamSimple: () => ({
                async *[Symbol.asyncIterator]() { yield { type: "start" }; },
                result() { enteredResult.resolve(); return replyReady.promise; },
            }),
        };
        const instance = modelExport({ module_id: "pi_codex", contract_version: "v1",
            module_config: { implementation: "fixture" } });
        const params = { stream, request: { model: { model: "fixture" }, messages: [],
            tools: [], instructions: [], reasoning: {}, cache: {}, limits: {}, sampling: {}, tool_choice: "None" } };
        const result = instance.invoke("stream", params, { signal: controller.signal,
            hostCall: () => assert.fail("no frames in this fixture") });
        await enteredResult.promise;
        controller.abort(stop);
        replyReady.resolve(assistant);
        const { terminal, event_count } = await result;
        t.diagnostic(`stream=${stream}: ${terminal.kind}; terminal payload reads=${canonicalReads}`);
        assert.equal(terminal.kind, "stream_error");
        assert.equal(terminal.failure.kind, "interrupted");
        assert.deepEqual(terminal.failure.completed_messages, []);
        assert.equal(event_count, 0);
        assert.equal(canonicalReads, 0);

        const ordinary = await instance.invoke("stream", params, { signal: new AbortController().signal,
            hostCall: () => assert.fail("no frames in this fixture") });
        assert.equal(ordinary.terminal.kind, "response");
        assert.equal(ordinary.terminal.response.messages[0].parts[0].payload.Text.text, "late response");
    }
    delete globalThis.fixturePiRuntime;
});

test("Pi sampling omits observation-only rows without scanning their parts twice", async t => {
    const citation = { Citation: { citation: { type: "url", url: "https://example.invalid/source" } } };
    const hosted = { HostedToolActivity: { activity: { id: "search", kind: "web_search",
        status: { state: "completed" }, action: { type: "search" } } } };
    let reads = 0, sampled;
    const count = 50_000;
    const observations = Array.from({ length: count }, (_, index) => ({
        get payload() { reads++; return index % 2 ? citation : hosted; },
    }));
    const row = parts => ({ role: "Assistant", metadata: null, parts });
    const text = { payload: { Text: { text: "answer" } } };
    const localOpaque = { payload: { Opaque: { format: "local-only", data: null } } };
    globalThis.fixturePiRuntime = {
        getModel: () => ({ maxTokens: 20 }),
        streamSimple: (_, input) => {
            sampled = input.messages;
            return {
                async *[Symbol.asyncIterator]() { yield { type: "start" }; },
                async result() { return { stopReason: "stop", model: "fixture",
                    content: [{ type: "text", text: "next" }],
                    usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0 } }; },
            };
        },
    };
    t.after(() => { delete globalThis.fixturePiRuntime; });
    const instance = modelExport({ module_id: "pi_codex", contract_version: "v1",
        module_config: { implementation: "fixture" } });
    const result = await instance.invoke("stream", { stream: false, request: {
        model: { model: "fixture" },
        messages: [row(observations), row([text, { payload: citation }]), row([]),
            row([{ payload: hosted }, localOpaque])],
        tools: [], instructions: [], reasoning: {}, cache: {}, limits: {}, sampling: {}, tool_choice: "None",
    } }, { signal: new AbortController().signal, hostCall: () => assert.fail("no frames in this fixture") });
    assert.equal(result.terminal.kind, "response");
    assert.deepEqual(sampled.map(message => message.content), [[{ type: "text", text: "answer" }], [], []]);
    t.diagnostic(`observation-only part reads: ${reads}`);
    assert.equal(reads, count);
    const journalRow = row([{ payload: citation }]);
    assert.deepEqual(piHistoryProjector({})(journalRow).content, []);
    assert.deepEqual(piModelProjector({})(journalRow).content, []);
});

test("Pi Stop settles a request even when the provider terminal stays pending", async t => {
    const entered = Promise.withResolvers(), stalled = Promise.withResolvers();
    const controller = new AbortController(), reason = new Error("stop at terminal");
    let providerSignal, hostFrames = 0;
    globalThis.fixturePiRuntime = {
        getModel: () => ({ maxTokens: 20 }),
        streamSimple: (_, __, options) => {
            providerSignal = options.signal;
            return {
                async *[Symbol.asyncIterator]() { yield { type: "start" }; },
                result() { entered.resolve(); return stalled.promise; },
            };
        },
    };
    t.after(() => { delete globalThis.fixturePiRuntime; });
    const instance = modelExport({ module_id: "pi_codex", contract_version: "v1",
        module_config: { implementation: "fixture" } });
    const params = { stream: true, request: { model: { model: "fixture" }, messages: [],
        tools: [], instructions: [], reasoning: {}, cache: {}, limits: {}, sampling: {}, tool_choice: "None" } };
    const request = instance.invoke("stream", params, { signal: controller.signal,
        hostCall() { hostFrames++; } });
    await entered.promise;
    controller.abort(reason);
    // One I/O turn is enough to settle an aborted local wait, independently
    // of whether Pi acknowledges cancellation or completes its own terminal.
    const outcome = await Promise.race([request, new Promise(resolve => setImmediate(() => resolve(null)))]);
    t.diagnostic("invocation settled before provider=" + (outcome !== null));
    // Provider errors arriving after our terminal must also be observed.
    stalled.reject(new Error("provider cleanup finished later"));
    await request;
    assert.equal(providerSignal.aborted, true);
    assert.equal(outcome?.terminal.kind, "stream_error");
    assert.equal(outcome.terminal.failure.kind, "interrupted");
    assert.equal(outcome.terminal.failure.message, reason.message);
    assert.equal(hostFrames, 0);
});

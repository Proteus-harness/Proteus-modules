import test from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";

const hook = registerHooks({
    resolve(specifier, context, next) {
        if (context.parentURL?.endsWith("/pi-runtime/loop.mjs") ||
            context.parentURL?.endsWith("/pi-runtime/tool-arguments.mjs")) {
            const exports = {
                "agent-loop.js": "export const runAgentLoop = (...args) => globalThis.piTestLoop(...args)",
                "system-prompt.js": "export const buildSystemPrompt = () => 'system prompt'",
                "index.js": "export const createToolDefinition = () => ({}); export const validateToolArguments = () => ({})",
                "settings-defaults.js": "export const SETTINGS_DEFAULTS = { retry: {} }",
                "retry.js": "export const retryDelayMs = () => 0",
                "messages.js": "export const convertToLlm = rows => rows",
                "compaction.js": "export const estimateContextTokens = rows => globalThis.piTestEstimate(rows)",
                "./model-catalog.mjs": "export const resolveModel = () => ({ id:'model',provider:'fixture',api:'test',contextWindow:5000,maxTokens:100 })",
            };
            const stub = exports[specifier.split("/").at(-1)] || exports[specifier];
            if (stub) return { url: "data:text/javascript," + encodeURIComponent(stub), shortCircuit: true };
        }
        return next(specifier, context);
    },
});
const { workflow } = await import("../loop.mjs");
hook.deregister();
import { message, reply } from "../../../tests/fixtures/workflow-model.mjs";

test("Pi initializes a long transcript without bulk slice and front insertion", async t => {
    const count = 50_001;
    const history = Array.from({ length: count }, (_, i) => message(i === count - 2 ? "Assistant" : "User", `row ${i}`));
    let slices = 0, shifts = 0, estimated;
    const { slice, unshift } = Array.prototype;
    Array.prototype.slice = function (...args) {
        if (this.length === count && this[0]?.timestamp === 0 && args[0] === 0) slices += Math.max(0, count - 1);
        return Reflect.apply(slice, this, args);
    };
    Array.prototype.unshift = function (...args) {
        if (this.length === count - 1 && this[0]?.timestamp === 0) shifts += this.length;
        return Reflect.apply(unshift, this, args);
    };
    t.after(() => {
        Array.prototype.slice = slice;
        Array.prototype.unshift = unshift;
        delete globalThis.piTestLoop;
        delete globalThis.piTestEstimate;
    });
    globalThis.piTestEstimate = rows => {
        assert.equal(rows.length, count);
        assert.equal(rows[0].role, "user");
        assert.equal(rows[0].content[0].text, "row 0");
        assert.equal(rows.at(-1).content[0].text, `row ${count - 1}`);
        assert.equal(rows.at(-2).usage.totalTokens, 17);
        estimated = true;
        return { tokens: 123 };
    };
    globalThis.piTestLoop = async (...args) => {
        const [tail, context, , , , streamFn] = args;
        assert.equal(tail.length, 1);
        assert.equal(tail[0].content[0].text, `row ${count - 1}`);
        const rows = context.messages;
        assert.equal(rows.length, count);
        assert.deepEqual(rows[0], { role: "system", content: "system prompt", timestamp: 0 });
        assert.equal(rows[1].content[0].text, "row 0");
        assert.equal(rows.at(-1).content[0].text, `row ${count - 2}`);
        const stream = await streamFn();
        return [await stream.result()];
    };
    // The SDK double only drives the first stream callback. All production
    // history projection, token preparation and reply handling remain intact.
    const outcome = await workflow({ task: { cwd: "/work", text: "continue" }, history,
        runtime: { instructions: [], model_ref: { provider: "fixture", model: "model" }, reasoning: {},
            model_context: [{ kind: "usage", last_tokens: 17 }] },
    }, {
        signal: new AbortController().signal,
        async hostCall(method, params) {
            if (method === "host.context.build") return { chunks: [] };
            if (method === "host.tools.select") return { output: { tools: [] } };
            if (method === "host.context.prepare") {
                assert.ok(params.input.messages === history,
                    "first preparation should borrow all canonical history references");
                assert.equal(params.input.token_estimate, 123);
                return { output: { messages: params.input.messages, changed: false }, target: null };
            }
            if (method === "host.model.stream.start") return { stream_id: "fixture" };
            if (method === "host.model.stream.next") return { type: "response", response: reply("done") };
            if (method === "host.history.checkpoint") return { revision: null };
            if (method === "host.events.emit") return {};
            throw new Error(method);
        },
    });
    assert.equal(outcome.status, "success", JSON.stringify(outcome.failure));
    assert.equal(outcome.result.output.text, "done");
    assert.equal(history.length, count, "appending a reply must detach the borrowed history");
    assert.equal(history.at(-1).parts[0].payload.Text.text, `row ${count - 1}`);
    // Confirm the actual preparation used the projected estimator rows.
    assert.equal(estimated, true, JSON.stringify(outcome.failure));
    t.diagnostic(`bulk projected reference copies=${slices + shifts}`);
    assert.equal(slices + shifts, 0);
});

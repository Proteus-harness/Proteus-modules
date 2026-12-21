import test from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { fileURLToPath } from "node:url";
import { workerWire } from "../../../tests/fixtures/worker-wire.mjs";
import { message, reply } from "../../../tests/fixtures/workflow-model.mjs";
import { preparation, preparationFromJsonLine } from "../compaction.mjs";

const request = {
    model: { provider: "openai_codex", model: "gpt-6.1-sol" },
    reasoning: { effort: "high", summary: true },
};
const latest = message("User", "Keep the current user request");
const history = (marker, repeats) => Array.from({ length: 24 }, (_, i) =>
    message(i % 2 ? "Assistant" : "User", (marker + "\n").repeat(repeats))).concat(latest);
const compacted = history("CURRENT_CONTEXT", 420);
const expanded = history("EXPANDED_CONTEXT", 6200);

async function observe(prepare, previous, changed, originalEstimate, estimate) {
    const sampled = [];
    const result = await prepare({
        event: {
            event: "before_context",
            input: { request, messages: previous, reason: "pi_before_sampling", token_estimate: originalEstimate },
            output: { changed: true, messages: changed, token_estimate: estimate, user_message_replacements: [] },
        },
    }, {
        signal: new AbortController().signal,
        async hostCall(method, { request: input }) {
            assert.equal(method, "host.model.complete");
            assert.deepEqual(input.tools, []);
            const text = input.messages.flatMap(row => row.parts.map(part => part.payload.Text?.text ?? "")).join("\n");
            assert.match(text, /(?:CURRENT|EXPANDED)_CONTEXT/);
            assert.doesNotMatch(text, /OBSOLETE_CONTEXT/);
            sampled.push(text);
            return reply("Summary of the updated candidate.");
        },
    });
    return { result: result.result, sampled };
}

for (const [path, prepare] of [["direct", preparation], ["JSON-line", preparationFromJsonLine]]) {
    test(`${path}: a prior trim does not spend another model call using the old high estimate`, async t => {
        const previous = history("OBSOLETE_CONTEXT", 6200);
        const { result, sampled } = await observe(prepare, previous, compacted, 750_000, 39_900);
        t.diagnostic(`post-trim model calls: ${sampled.length}`);
        assert.equal(sampled.length, 0);
        assert.deepEqual(result, { action: "continue" });
    });
    test(`${path}: a prior expansion uses its own high estimate and unchanged surviving turn`, async t => {
        const { result, sampled } = await observe(prepare, compacted, expanded, 39_900, 750_000);
        t.diagnostic(`post-expansion model calls: ${sampled.length}`);
        assert.ok(sampled.length > 0);
        assert.ok(sampled.some(text => text.includes("EXPANDED_CONTEXT")));
        assert.equal(result.action, "context_preparation");
        assert.equal(result.output.original_token_estimate, 750_000);
        assert.equal(result.output.messages.at(-1), latest);
    });
    test(`${path}: an unmeasured changed candidate is re-estimated from its own rows`, async t => {
        const previous = history("OBSOLETE_CONTEXT", 6200);
        const shortened = await observe(prepare, previous, compacted, 750_000, null);
        const longer = await observe(prepare, compacted, expanded, 39_900, null);
        t.diagnostic(`unmeasured shortened/expanded calls: ${shortened.sampled.length}/${longer.sampled.length}`);
        assert.equal(shortened.sampled.length, 0);
        assert.equal(shortened.result.action, "continue");
        assert.ok(longer.sampled.some(text => text.includes("EXPANDED_CONTEXT")));
        assert.equal(longer.result.action, "context_preparation");
        assert.ok(longer.result.output.original_token_estimate > 500_000 - 16_384);
        assert.equal(longer.result.output.messages.at(-1), latest);
    });
}

test("stock Pi hook process bases subsequent model callbacks on the previous hook's candidate", { timeout: 15_000 }, async t => {
    const program = fileURLToPath(new URL("../../../tool/pi-tools/worker.mjs", import.meta.url));
    const child = spawn(process.execPath, [program], { stdio: ["pipe", "pipe", "pipe"], signal: t.signal });
    const exited = once(child, "exit");
    let stderr = "", wireFailure;
    child.stderr.on("data", data => { stderr += data; });
    const callbacks = new Map();
    const wire = workerWire(child, frame => {
        if (frame.method !== "host.model.complete") {
            wireFailure = frame;
            return;
        }
        const key = frame.params.invocation_id;
        const calls = callbacks.get(key) ?? [];
        calls.push(frame.params.params.request);
        callbacks.set(key, calls);
        wire.write({ jsonrpc: "2.0", id: frame.id, result: reply("Summary of the new candidate.") });
    });
    function call(id, method, params) {
        return new Promise(resolve => {
            wire.register(id, resolve);
            wire.write({ jsonrpc: "2.0", id, method, params });
        });
    }
    const selected = { slot: "hook", module_id: "pi_compact" };
    try {
        const started = await call("h:1:0", "initialize", { protocol_version: "proteus.component/v1", component_id: "pi",
            exports: [{ ...selected, contract_version: "v1", composition: "ordered_many", module_config: {}, host_features: [] }] });
        assert.ok(started.result, stderr);
        const previous = history("OBSOLETE_CONTEXT", 6200);
        async function run(index, before, after, beforeEstimate, afterEstimate) {
            const id = "h:1:" + index;
            const frame = await call(id, "hook.invoke", {
                export: selected,
                lineage: { root_invocation_id: id, parent_invocation_id: null, depth: 0 },
                params: { event: { event: "before_context",
                    input: { request, messages: before, reason: "pi_before_sampling", token_estimate: beforeEstimate },
                    output: { changed: true, messages: after, token_estimate: afterEstimate, user_message_replacements: [] },
                } },
            });
            assert.equal(wireFailure, undefined);
            assert.equal(frame.error, undefined, stderr);
            return { result: frame.result.result, requests: callbacks.get(id) ?? [] };
        }
        const low = await run(1, previous, compacted, 750_000, 0);
        const high = await run(2, compacted, expanded, 39_900, null);
        t.diagnostic(`wire shortened/expanded model callbacks: ${low.requests.length}/${high.requests.length}`);
        assert.equal(low.requests.length, 0);
        assert.deepEqual(low.result, { action: "continue" });
        assert.ok(high.requests.length > 0);
        assert.equal(high.result.action, "context_preparation");
        assert.deepEqual(high.result.output.messages.at(-1), latest);
        for (const { tools } of high.requests) assert.deepEqual(tools, []);
    } finally {
        child.stdin.end();
        const [code] = await exited;
        assert.equal(code, 0, stderr);
        wire.closeReader();
    }
});

import test from "node:test";
import assert from "node:assert/strict";
import { setImmediate as yieldIO } from "node:timers/promises";
import { message } from "../../../tests/fixtures/workflow-model.mjs";
import { createCompactionExport } from "../compaction.mjs";

const binding = { slot: "hook", module_id: "opencode_compact", contract_version: "v1",
    composition: "ordered_many", module_config: {} };
const rowCount = 4097;

function hookInput(phase, onStop) {
    let indexed = 0, projected = 0;
    const messages = Array.from({ length: rowCount }, (_, i) => {
        const row = message(i % 2 ? "User" : "Assistant", "Saved discussion " + i);
        let reads = 0;
        return { ...row, get parts() {
            if (++reads === 1 && ++indexed === 1 && phase === "index")
                setImmediate(onStop);
            if (reads === 2 && ++projected === 1 && phase === "projection")
                setImmediate(onStop);
            return row.parts;
        } };
    });
    const request = {
        model: { provider: "opencode-go", model: "deepseek-v4.1-flash" },
        messages, instructions: [], tools: [], limits: {}, reasoning: { effort: "high" },
    };
    const input = { event: { event: "before_context",
        input: { messages, request, token_estimate: null, window_tokens: 200_000, reason: "manual" },
        output: { messages, changed: false, token_estimate: null, user_message_replacements: [] },
    } };
    return { input, counts: () => [indexed, projected] };
}

for (const phase of ["index", "projection"]) {
    test(`stock compaction observes Stop during saved history ${phase}`, async t => {
        const controller = new AbortController(), stop = new Error(`Stop during ${phase}`);
        const { input, counts } = hookInput(phase, () => controller.abort(stop));
        const hostCalls = [];
        const outcome = await createCompactionExport(binding, { jsonLineInput: true }).invoke("hook.invoke", input, {
            signal: controller.signal,
            hostCall(method) {
                hostCalls.push(method);
                throw new Error("fixture did not request a summary");
            },
        }).then(value => ({ value }), error => ({ error }));
        await yieldIO();
        const [indexed, projected] = counts();
        t.diagnostic(`${phase}: indexed=${indexed}; projected=${projected}; summary calls=${hostCalls.length}`);
        if (phase === "index") {
            assert.ok(indexed > 0 && indexed <= 1024, "Stop must bound the unfinished index");
            assert.equal(projected, 0);
        } else {
            assert.equal(indexed, rowCount);
            assert.ok(projected > 0 && projected <= 1024, "Stop must bound the unfinished projection");
        }
        assert.equal(outcome.error, stop);
        assert.deepEqual(hostCalls, []);
    });
}

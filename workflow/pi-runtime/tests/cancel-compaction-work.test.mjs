import test from "node:test";
import assert from "node:assert/strict";
import { setImmediate as turn } from "node:timers/promises";
import { message, reply } from "../../../tests/fixtures/workflow-model.mjs";
import { preparationFromJsonLine } from "../compaction.mjs";

const count = 4097;
const request = {
    model: { provider: "openai_codex", model: "gpt-6.1-sol" },
    reasoning: { effort: "high", summary: true },
};

function input(messages, estimate) {
    return { event: { event: "before_context",
        input: { request, token_estimate: estimate, reason: "pi_before_sampling" },
        output: { messages, changed: false, user_message_replacements: [] },
    } };
}

for (const phase of ["no-op validation", "projection", "entry assembly"]) {
    test(`Pi compaction observes Stop during ${phase}`, async t => {
        const controller = new AbortController();
        const stop = new Error(`Stop during ${phase}`);
        let projected = 0, assembled = 0, samples = 0;
        const messages = Array.from({ length: count }, (_, i) => {
            // A normal user/assistant transcript with an ordinary user tail.
            const row = message(i % 2 ? "Assistant" : "User", "Saved discussion " + i);
            const parts = row.parts;
            let assembledRow = false;
            return { ...row, parts: Object.defineProperty(parts, "entries", { value() {
                if (++projected === 1 && phase !== "entry assembly") setImmediate(() => controller.abort(stop));
                return Array.prototype.entries.call(this);
            } }), get id() {
                if (!assembledRow) {
                    assembledRow = true;
                    if (++assembled === 1 && phase === "entry assembly") setImmediate(() => controller.abort(stop));
                }
                return row.id;
            } };
        });
        const outcome = await preparationFromJsonLine(input(messages, phase === "no-op validation" ? 20_000 : 510_000), {
            signal: controller.signal,
            hostCall(method) {
                assert.equal(method, "host.model.complete");
                samples++;
                return reply("Earlier discussion.");
            },
        }).then(value => ({ value }), error => ({ error }));
        await turn();
        t.diagnostic(`projected=${projected}; assembled=${assembled}; summary-calls=${samples}`);
        if (phase === "entry assembly") {
            assert.equal(projected, count);
            assert.equal(assembled, 1024);
        } else {
            // The no-op path already skips entirely plain user rows.
            assert.equal(projected, phase === "projection" ? 1024 : 512);
            assert.equal(assembled, 0);
        }
        assert.equal(outcome.error, stop);
        assert.equal(samples, 0);
    });
}

test("Pi compaction keeps long valid no-op input unchanged with no host calls", async () => {
    const messages = Array.from({ length: count }, (_, i) =>
        message(i % 2 ? "Assistant" : "User", "Saved discussion " + i));
    const snapshot = structuredClone(messages);
    const result = await preparationFromJsonLine(input(messages, 20_000), {
        signal: new AbortController().signal,
        hostCall: () => assert.fail("no summary needed"),
    });
    assert.deepEqual(result, { result: { action: "continue" } });
    assert.deepEqual(messages, snapshot);
});

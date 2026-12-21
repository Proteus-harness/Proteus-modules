import test from "node:test";
import assert from "node:assert/strict";
import { message, reply } from "../../../tests/fixtures/workflow-model.mjs";
import { preparation, preparationFromJsonLine } from "../compaction.mjs";

const request = {
    model: { provider: "openai_codex", model: "gpt-6.1-sol" },
    reasoning: { effort: "high", summary: true },
};
function rows() {
    const stale = message("Assistant", "prior answer");
    stale.metadata = { pi_usage: { input_tokens: 510000, output_tokens: 2 } };
    return [
        message("User", "earlier instruction"),
        message("Assistant", "earlier answer"),
        message("User", "current context ".repeat(8000)),
        stale,
        message("User", "keep this current input"),
    ];
}

for (const [name, prepare] of [["direct", preparation], ["JSON-line", preparationFromJsonLine]]) {
    async function run({ originalEstimate, currentEstimate, changed }) {
        const messages = rows();
        const before = JSON.stringify(messages);
        let calls = 0;
        const result = await prepare({ event: {
            event: "before_context",
            input: { request, reason: "pi_before_sampling", token_estimate: originalEstimate },
            output: { messages, changed, token_estimate: currentEstimate, user_message_replacements: [] },
        } }, {
            signal: new AbortController().signal,
            async hostCall(method) {
                assert.equal(method, "host.model.complete");
                ++calls;
                return reply("Earlier work summary.");
            },
        });
        assert.equal(JSON.stringify(messages), before);
        return { result: result.result, messages, calls };
    }

    test(name + " chained trim uses the replacement estimate rather than summarizing twice", async () => {
        const { result, calls } = await run({ originalEstimate: 510000, currentEstimate: 32000, changed: true });
        assert.equal(result.action, "continue");
        assert.equal(calls, 0);
    });

    test(name + " chained trim without an estimate ignores measured usage from the old prompt", async () => {
        const { result, calls } = await run({ originalEstimate: null, currentEstimate: null, changed: true });
        assert.equal(result.action, "continue");
        assert.equal(calls, 0);
    });

    test(name + " a large replacement can still trigger compaction despite a small original estimate", async () => {
        const { result, messages, calls } = await run({ originalEstimate: 1, currentEstimate: 510000, changed: true });
        assert.equal(result.action, "context_preparation");
        assert.equal(result.output.original_token_estimate, 510000);
        assert.equal(result.output.messages.at(-1).id, messages.at(-1).id);
        assert.ok(calls >= 1);
    });

    test(name + " unchanged input still uses its original estimate", async () => {
        const { result, calls } = await run({ originalEstimate: 32000, currentEstimate: null, changed: false });
        assert.equal(result.action, "continue");
        assert.equal(calls, 0);
    });
}

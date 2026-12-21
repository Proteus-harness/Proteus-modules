import test from "node:test";
import assert from "node:assert/strict";
import { createPromptExport } from "../prompt.mjs";
import { projectInstructions } from "../instructions.mjs";
import { message } from "../../../tests/fixtures/workflow-model.mjs";

const model = { provider: "openai", model: "gpt-6.1-sol" };

test("unchanged OpenCode hook history never stages message references", async t => {
    const rows = Array.from({ length: 4097 }, (_, i) => message(i % 2 ? "Assistant" : "User", "notes " + i));
    const originals = new Set(rows);
    const push = Array.prototype.push;
    let staged = 0;
    Array.prototype.push = function (...items) {
        for (const item of items) if (originals.has(item)) staged++;
        return push.apply(this, items);
    };
    let result;
    try {
        const hook = createPromptExport({ slot: "hook", module_id: "opencode_prompt", contract_version: "v1", composition: "ordered_many", module_config: {} });
        const request = { model, messages: rows, instructions: [], tools: [{ name: "read" }] };
        ({ result } = await hook.invoke("hook.invoke", { event: { event: "before_model", request } },
            { signal: new AbortController().signal }));
    } finally {
        Array.prototype.push = push;
    }
    t.diagnostic(`staged original row references: ${staged}`);
    assert.equal(result.action, "model_instructions");
    assert.ok(!Object.hasOwn(result, "messages"));
    assert.equal(staged, 0, "unchanged history must not stage message references");
});

test("optional prompt projection preserves inserted, dropped and sparse row semantics", () => {
    const first = message("User", "first"), second = message("Assistant", "second"), third = message("User", "third");
    second.metadata = { "opencode/synthetic": [{ type: "synthetic", text: "rules",
        metadata: { instruction: { paths: ["AGENTS.md"] } } }] };
    const derived = message("User", "outdated");
    derived.metadata = { "opencode/instruction_projection": { type: "synthetic" } };
    const plain = [first, third];
    assert.equal(projectInstructions(plain, model, { omitUnchanged: true }), undefined);
    assert.notEqual(projectInstructions(plain, model), plain);
    for (const rows of [
        [first, second, third], [first, derived, third],
        [first, , third], [first, third, ,], new Array(2),
        [first, , second, derived, , third, ,],
    ]) {
        const expected = projectInstructions(rows, model);
        const projected = projectInstructions(rows, model, { omitUnchanged: true });
        assert.deepEqual(projected, expected);
        assert.equal(projected.length, Object.keys(projected).length);
    }
    assert.throws(() => projectInstructions([first, null], model, { omitUnchanged: true }), TypeError);
});

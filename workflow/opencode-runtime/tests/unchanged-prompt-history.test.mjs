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

test("optional prompt projection preserves inserted, dropped and sparse row semantics", async () => {
    const first = message("User", "first"), second = message("Assistant", "second"), third = message("User", "third");
    second.metadata = { "opencode/synthetic": [{ type: "synthetic", text: "rules",
        metadata: { instruction: { paths: ["AGENTS.md"] } } }] };
    const derived = message("User", "outdated");
    derived.metadata = { "opencode/instruction_projection": { type: "synthetic" } };
    const plain = [first, third];
    assert.equal(await projectInstructions(plain, model, { omitUnchanged: true }), undefined);
    assert.notEqual(await projectInstructions(plain, model), plain);
    for (const rows of [
        [first, second, third], [first, derived, third],
        [first, , third], [first, third, ,], new Array(2),
        [first, , second, derived, , third, ,],
    ]) {
        const expected = await projectInstructions(rows, model);
        const projected = await projectInstructions(rows, model, { omitUnchanged: true });
        assert.deepEqual(projected, expected);
        assert.equal(projected.length, Object.keys(projected).length);
    }
    await assert.rejects(projectInstructions([first, null], model, { omitUnchanged: true }), TypeError);
});

test("Stop interrupts BeforeModel while it projects a long history", async t => {
    const hook = createPromptExport({ slot: "hook", module_id: "opencode_prompt", contract_version: "v1",
        composition: "ordered_many", module_config: {} });
    const row = message("User", "ordinary retained text");
    const controller = new AbortController();
    const stop = new Error("Stop");
    let visits = 0;
    Object.defineProperty(row, "metadata", { get() {
        if (++visits === 1) setImmediate(() => controller.abort(stop));
        return null;
    } });
    const request = { model, messages: Array(50_000).fill(row), instructions: [], tools: [] };
    const pending = hook.invoke("hook.invoke", { event: { event: "before_model", request } },
        { signal: controller.signal });
    const outcome = await pending.then(() => null, error => error);
    t.diagnostic(`metadata reads before Stop: ${visits}`);
    assert.equal(outcome, stop);
    assert.ok(visits > 0 && visits <= 2048);
});

test("BeforeModel Stop also bounds the part scan of one wide saved row", async t => {
    const hook = createPromptExport({ slot: "hook", module_id: "opencode_prompt", contract_version: "v1",
        composition: "ordered_many", module_config: {} });
    const row = message("User", "retained details"), controller = new AbortController();
    const stop = new Error("Stop inside a wide row");
    let visits = 0;
    row.parts = Array(50_000).fill({ get payload() {
        if (++visits === 1) setImmediate(() => controller.abort(stop));
        return { Text: { text: "saved data" } };
    } });
    const request = { model, messages: [row], instructions: [], tools: [] };
    const outcome = await hook.invoke("hook.invoke", { event: { event: "before_model", request } },
        { signal: controller.signal }).then(() => null, error => error);
    t.diagnostic(`wide row parts visited before Stop: ${visits}`);
    assert.equal(outcome, stop);
    assert.ok(visits > 0 && visits <= 1024);
});

test("batched instruction extraction keeps sparse and duplicate ToolResult records in order", async () => {
    const row = message("Tool", "");
    row.parts = Array(2050);
    const event = { type: "synthetic", text: "rules",
        metadata: { instruction: { paths: ["AGENTS.md"] } } };
    const part = { payload: { ToolResult: { result: {
        metadata: { "opencode/synthetic": [event, , event] },
    } } } };
    row.parts[3] = part;
    row.parts[2049] = part;
    const expected = await projectInstructions([row], model);
    const actual = await projectInstructions([row], model, { signal: new AbortController().signal });
    assert.deepEqual(actual, expected);
    assert.equal(actual.length, 2);
});

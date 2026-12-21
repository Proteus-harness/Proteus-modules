import { test } from "node:test";
import assert from "node:assert/strict";
import { make, render } from "@opencode/core/session/system-prompt";
import { createPromptExport } from "../prompt.mjs";
import { nativeSystemPrompt } from "../system-prompt.mjs";
import { message } from "../../../tests/fixtures/workflow-model.mjs";

test("native generic template dynamically reflects actual tool names", async () => {
    const model = { provider: "test", model: "unmatched-model" };
    for (const names of [[], ["shell"], ["read", "edit", "write", "shell"]]) {
        assert.equal(await nativeSystemPrompt(model, names), make(names));
    }
    assert.ok(!make([]).includes("oldString"));
    assert.ok(make(["edit"]).includes("oldString"));
});

test("actual upstream provider plugins select GPT, Astra and Anthropic instructions", async () => {
    const tools = ["shell", "read", "edit", "write"];
    const base = make(tools);
    const gpt = await nativeSystemPrompt({ provider: "openai", model: "gpt-6.1-sol" }, tools);
    const astra = await nativeSystemPrompt({ provider: "openai", model: "gpt-6-astra" }, tools);
    const claude = await nativeSystemPrompt({ provider: "anthropic", model: "claude-sonnet-5-5" }, tools);
    assert.notEqual(gpt, base);
    assert.notEqual(astra, gpt);
    assert.ok(claude.startsWith(base));
    assert.ok(claude.includes("# Code comments"));
});

test("upstream honors an explicit agent system override", async () => {
    const tools = ["shell", "edit"];
    const custom = "Agent system ${OPENCODE_TOOL_GUIDANCE}";
    const result = await nativeSystemPrompt({ provider: "openai", model: "gpt-6.1-sol" }, tools, custom);
    // Native optimize skips configured agent.system entirely.
    assert.equal(result, custom);
    assert.notEqual(result, render(custom, tools));
});

test("hook applies actual prompt to the current request model and tool set", async () => {
    const hook = createPromptExport({ slot: "hook", module_id: "opencode_prompt", contract_version: "v1", composition: "ordered_many", module_config: {} });
    const request = { model: { provider: "openai", model: "gpt-6.1-sol" }, messages: [], instructions: [], tools: [{ name: "shell" }] };
    const output = await hook.invoke("hook.invoke", { event: { event: "before_model", request } }, { signal: new AbortController().signal });
    assert.equal(output.result.instructions[0].text, await nativeSystemPrompt(request.model, ["shell"]));
    assert.equal(output.result.action, "model_instructions");
    assert.equal(Object.hasOwn(output.result, "messages"), false);
    const instruction = { type: "synthetic", text: "Scoped", metadata: { instruction: { paths: ["AGENTS.md"] } } };
    request.messages = [{ id: "user2", role: "User", parts: [], metadata: { "opencode/synthetic": [instruction] } }];
    const projected = await hook.invoke("hook.invoke", { event: { event: "before_model", request } }, { signal: new AbortController().signal });
    assert.equal(projected.result.action, "model_context");
    assert.equal(projected.result.messages[1].id, "4e4735c1-774a-5ad4-854a-b698f461af76");
    assert.deepEqual(await hook.invoke("hook.invoke", { event: { event: "turn_started" } }, {}), { result: { action: "continue" } });
});

test("prompt-only hook response keeps canonical history on the host even for an established chat", async t => {
    const hook = createPromptExport({ slot: "hook", module_id: "opencode_prompt", contract_version: "v1",
        composition: "ordered_many", module_config: {} });
    const request = {
        model: { provider: "openai", model: "gpt-6.1-sol" },
        messages: Array.from({ length: 257 }, (_, i) =>
            message(i % 2 ? "Assistant" : "User", `Message ${i}: ` + "example saved work. ".repeat(80))),
        instructions: [{ kind: "System", priority: 0, text: "Existing instructions" }],
        tools: [{ name: "read" }],
    };
    const before = JSON.stringify(request);
    const inOut = () => hook.invoke("hook.invoke", { event: { event: "before_model", request } },
        { signal: new AbortController().signal });
    const { result } = await inOut();
    const serialized = Buffer.byteLength(JSON.stringify(result));
    const full = Buffer.byteLength(JSON.stringify({ ...result, action: "model_context", messages: request.messages }));
    t.diagnostic(`actual hook response ${serialized} bytes; full context equivalent ${full} bytes`);
    assert.equal(result.action, "model_instructions");
    assert.equal(Object.hasOwn(result, "messages"), false);
    assert.ok(serialized < full / 8);
    assert.equal(JSON.stringify(request), before);
    assert.deepEqual(result.instructions[0], request.instructions[0]);
    assert.equal(result.instructions[1].text, await nativeSystemPrompt(request.model, ["read"]));

    // Removing an obsolete derived row changes the actual request even
    // without a replacement. Do not misreport that as an instruction-only edit.
    const row = message("User", "stale derived content");
    row.metadata = { "opencode/instruction_projection": { type: "synthetic" } };
    request.messages.splice(1, 0, row);
    const changed = (await inOut()).result;
    assert.equal(changed.action, "model_context");
    assert.deepEqual(changed.messages, request.messages.filter(item => item !== row));
    assert.deepEqual(changed.instructions, result.instructions);
});

import test from "node:test";
import assert from "node:assert/strict";
import { estimateContext } from "@opencode/core/session/compaction";
import { canonical } from "../../../components/module-runtime-js/canonical.mjs";
import { nativeContext } from "../context-projection.mjs";
import { createBrokerWorkflowExport } from "../workflow.mjs";

test("estimate includes initial context but preparation still sees canonical history", async () => {
    const history = [canonical("User", { Text: { text: "Task" } }, "user")];
    const runtime = { model_ref: { provider: "opencode-go", model: "deepseek-v4.1-flash" },
        max_input_tokens: 50000, instructions: [], reasoning: { effort: "high" } };
    let prepared, request;
    const broker = createBrokerWorkflowExport({ slot: "workflow", module_id: "opencode_loop",
        contract_version: "v1", composition: "select_one", module_config: {} });
    await broker.invoke("run", { task: { text: "Task", cwd: "/work" }, history, runtime }, {
        signal: new AbortController().signal,
        async hostCall(method, p) {
            if (method === "host.events.emit") return {};
            if (method === "host.context.build") return { chunks: [
                { source: "opencode:instructions", content: "project notes ".repeat(512), render_mode: "verbatim" },
            ] };
            if (method === "host.tools.select") return { output: { tools: [] } };
            if (method === "host.context.prepare") {
                prepared = structuredClone(p.input);
                return { output: { messages: p.input.messages, changed: false } };
            }
            if (method === "host.model.stream.start") request = structuredClone(p.request);
            throw new Error("stop before sampling");
        },
    });
    assert.deepEqual(prepared.messages, history);
    assert.deepEqual(prepared.request.messages, history);
    assert.equal(request.messages.length, 2);
    const input = { ...prepared, request, token_estimate: null };
    assert.equal(prepared.token_estimate, estimateContext(await nativeContext(input, request.messages)));
    assert.ok(prepared.token_estimate > estimateContext(await nativeContext(input, history)));
});

test("OpenCode compaction visits a single text user part once after indexing results", async () => {
    let visits = 0;
    const part = payload => ({ get payload() { visits++; return payload; } });
    const image = { image: { mime_type: "image/png", data: "aW1hZ2U=" } };
    const messages = [
        { id: "simple", role: "User", parts: [part({ Text: { text: "Task" } })] },
        { id: "mixed", role: "User", parts: [
            part({ Text: { text: "Inspect" } }), part({ Image: image }),
            part({ Context: { chunk: { content: "with context" } } }),
            part({ FileRef: { path: "notes.txt" } }),
        ] },
    ];
    const input = { request: { model: { provider: "opencode-go", model: "deepseek-v4.1-flash" } } };
    const result = await nativeContext(input, messages);
    assert.deepEqual(result.messages.map(({ text, files }) => ({ text, files })), [
        { text: "Task", files: [] },
        { text: "Inspect\nwith context\n[File: notes.txt]", files: [
            { mime: "image/png", data: "aW1hZ2U=", source: { type: "inline" } },
        ] },
    ]);
    // A normal text row is visited once to index results and once to project;
    // mixed attachment rows keep the exact existing projection.
    assert.equal(visits, 14);
});

test("user compaction retains the attachment diagnostic before unsupported text parts", async () => {
    const input = { request: { model: { provider: "opencode-go", model: "deepseek-v4.1-flash" } } };
    const unrelated = { payload: { Unknown: {} } };
    const invalid = { payload: { Image: { image: { mime_type: "image/png", path: "ordinary.png" } } } };
    const row = (...parts) => ({ id: "bad", role: "User", parts });
    await assert.rejects(nativeContext(input, [row(unrelated, invalid)]), /non-inline image/);
    await assert.rejects(nativeContext(input, [row(unrelated)]), /Unsupported OpenCode compaction part Unknown/);
});

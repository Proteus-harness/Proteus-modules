import test from "node:test";
import assert from "node:assert/strict";
import { message, reply, toolReply } from "../../../tests/fixtures/workflow-model.mjs";
import { preparation, preparationFromJsonLine } from "../compaction.mjs";
import { workflow } from "../loop.mjs";
import { checkpointedRead } from "../../../tests/fixtures/workflow-bound-read.mjs";
import { canonical } from "../../../components/module-runtime-js/canonical.mjs";
const request = {
    model: { provider: "openai_codex", model: "gpt-6.1-sol" },
    reasoning: { effort: "high", summary: true },
};
test("Pi compact uses the bound model and retains the latest user turn", async () => {
    const messages = Array.from({ length: 24 }, (_, i) =>
        message(i % 2 ? "Assistant" : "User", "file /tmp/example\n".repeat(3000)),
    );
    messages.push(message("User", "keep this current input"));
    let samples = 0;
    const result = await preparation(
        {
            event: {
                event: "before_context",
                input: { request, token_estimate: 510000 },
                output: { messages, user_message_replacements: [] },
            },
        },
        {
            signal: new AbortController().signal,
            hostCall: async (method, { request: r }) => {
                assert.equal(method, "host.model.complete");
                assert.equal(r.tools.length, 0);
                assert.ok(
                    r.messages.some((m) =>
                        m.parts.some((p) => p.payload.Text?.text.includes("file /tmp/example")),
                    ),
                );
                assert.ok(r.instructions[0].text.length > 10);
                samples++;
                return reply("Earlier work summary.");
            },
        },
    );
    assert.ok(samples >= 1);
    assert.equal(result.result.action, "context_preparation");
    assert.ok(result.result.output.messages.length < messages.length);
    assert.equal(result.result.output.messages.at(-1).id, messages.at(-1).id);
    assert.match(result.result.output.messages[0].parts[0].payload.Text.text, /Earlier work summary/);
});
test("Pi compact no-op skips plain user text but still reports the first unsupported row", async () => {
    const plain = message("User", "keep this input");
    const bad = payload => ({ ...plain, parts: [{ ...plain.parts[0], payload }] });
    const pathOnly = bad({ FileRef: { path: "description only" } });
    const first = bad({ FileRef: { path: 42 } });
    const later = bad({ Other: {} });
    const compact = messages => preparationFromJsonLine({
        event: {
            event: "before_context",
            input: { request, token_estimate: 1, reason: "pi_before_sampling" },
            output: { changed: false, messages },
        },
    }, {
        signal: new AbortController().signal,
        hostCall() { throw new Error("Below-threshold preparation must not call the host"); },
    });
    assert.deepEqual(await compact([plain, pathOnly]), { result: { action: "continue" } });
    await assert.rejects(compact([plain, first, later]), /Unsupported Pi message part: FileRef/);
});

test("upstream loop dispatches the model call once through the bound registry and checkpoints before it", async () => {
    const history = [message("User", "read the file")],
        estimates = [],
        trace = [];
    const call = { id: "r1", name: "read", args: { path: "note" }, surface: "function", raw_arguments: null };
    const tool = {
        name: "read",
        description: "Read a file",
        input_schema: { type: "object", properties: { path: { type: "string" } }, required: ["path"] },
    };
    let steps = 0,
        sampled;
    const read = checkpointedRead();
    const result = await workflow(
        {
            task: { cwd: "/work", text: "read the file" },
            history,
            runtime: { instructions: [], model_ref: request.model, reasoning: request.reasoning },
        },
        {
            signal: new AbortController().signal,
            async hostCall(method, p) {
                trace.push(method);
                if (method === "host.context.build") return { chunks: [] };
                if (method === "host.tools.select") return { output: { tools: [tool], metadata: null }, candidates: [{ name: tool.name, safety: "ReadOnly" }] };
                if (method === "host.context.prepare") {
                    estimates.push(p.input.token_estimate);
                    return { output: { messages: p.input.messages, changed: false }, target: null };
                }
                if (method === "host.model.stream.start") {
                    assert.match(p.request.instructions[0].text, /coding assistant running inside pi/);
                    sampled =
                        ++steps === 1
                            ? toolReply(call)
                            : reply("done");
                    if (steps === 2)
                        assert.equal(
                            p.request.messages.at(-1).parts[0].payload.ToolResult.result.output,
                            "test result",
                        );
                    return { stream_id: "stream" };
                }
                if (method === "host.model.stream.next") {
                    return { type: "response", response: sampled };
                }
                if (method === "host.history.checkpoint") return read.checkpoint(p);
                if (method === "host.tools.execute") return read.execute(p);
                if (method === "host.events.emit") return {};
                throw Error(method);
            },
        },
    );
    assert.equal(result.status, "success", JSON.stringify(result.failure));
    assert.equal(result.result.output.text, "done");
    assert.equal(steps, 2);
    // Current user, then fresh model usage + tool result.
    assert.deepEqual(estimates, [4, 108 + 3]);
    assert.equal(trace.filter((m) => m === "host.tools.execute").length, 1);
});

test("Pi estimates use Core's count without overwriting saved native counters", async () => {
    for (const [legacy, usage] of [
        [false, { input: 10, output: 7, cacheRead: 0, cacheWrite: 0, totalTokens: 17 }],
        [true, { input: 10, output: 7, cacheRead: 0, cacheWrite: 0, totalTokens: 17 }],
        [false, null],
        [true, null],
    ]) {
        const prior = message("Assistant", "original");
        prior.metadata = { pi_native: legacy ? { content: [], usage } : { header: { usage } } };
        const history = [prior, message("User", "next")];
        const original = structuredClone(history);
        let estimate, prepared, requested;
        const result = await workflow(
            {
                task: { cwd: "/work", text: "next" },
                history,
                runtime: { instructions: [], model_ref: request.model, reasoning: request.reasoning,
                    model_context: [{ kind: "usage", total_tokens: 101, last_tokens: 101 }] },
            },
            {
                signal: new AbortController().signal,
                async hostCall(method, p) {
                    if (method === "host.context.build") return { chunks: [] };
                    if (method === "host.tools.select") return { output: { tools: [] } };
                    if (method === "host.context.prepare") {
                        estimate = p.input.token_estimate;
                        prepared = structuredClone(p.input.messages);
                        return { output: { messages: p.input.messages, changed: false }, target: null };
                    }
                    if (method === "host.model.stream.start") {
                        requested = structuredClone(p.request.messages);
                        return { stream_id: "fixture" };
                    }
                    if (method === "host.model.stream.next") return { type: "response", response: reply("done") };
                    if (method === "host.history.checkpoint") return { revision: null };
                    if (method === "host.events.emit") return {};
                    throw new Error(method);
                },
            },
        );
        assert.equal(result.status, "success", JSON.stringify(result.failure));
        assert.equal(estimate, 102);
        assert.deepEqual(prepared, original);
        assert.deepEqual(requested, original);
        assert.deepEqual(history, original);
    }
});

test("Pi continuation samples a saved trailing tool result once and still checkpoints new ones", async () => {
    const old = { id: "saved-read", name: "read", args: { path: "old.txt" }, surface: "function", raw_arguments: null };
    const fresh = { ...old, id: "fresh-read", args: { path: "new.txt" } };
    const oldResult = { call_id: old.id, ok: true, output: "saved text", error: null, content: [], metadata: { unchanged: true } };
    const stored = {
        id: "committed-result", role: "Tool", phase: null, name: null, tool_call_id: old.id, metadata: null,
        parts: [{ part_id: "committed-part", provenance: "tool", scope: "conversation", payload: { ToolResult: { result: oldResult } } }],
    };
    const history = [message("User", "continue reading"), toolReply(old).messages[0], stored];
    const snapshots = [], effects = [], checkpoints = [];
    const read = checkpointedRead();
    const tool = { name: "read", description: "Read a file", input_schema: {
        type: "object", properties: { path: { type: "string" } }, required: ["path"],
    } };
    let sampled;
    const result = await workflow({
        task: { cwd: "/work", text: "continue reading" }, history,
        runtime: { instructions: [], model_ref: request.model, reasoning: request.reasoning },
    }, {
        signal: new AbortController().signal,
        async hostCall(method, p) {
            if (method === "host.events.emit") return {};
            if (method === "host.context.build") return { chunks: [] };
            if (method === "host.tools.select") return { output: { tools: [tool] } };
            if (method === "host.context.prepare")
                return { output: { messages: p.input.messages, changed: false }, target: null };
            if (method === "host.model.stream.start") {
                snapshots.push(structuredClone(p.request.messages));
                sampled = snapshots.length === 1 ? toolReply(fresh) : reply("done");
                return { stream_id: "fixture" };
            }
            if (method === "host.model.stream.next") return { type: "response", response: sampled };
            if (method === "host.history.checkpoint") {
                checkpoints.push(structuredClone(p.history.new_messages));
                return read.checkpoint(p);
            }
            if (method === "host.tools.execute") return read.execute(p, call => effects.push(call.id));
            throw new Error(method);
        },
    });
    assert.equal(result.status, "success", JSON.stringify(result.failure));
    assert.deepEqual(snapshots[0], history, "the saved tool result is not emitted twice into the model history");
    assert.deepEqual(snapshots[1].filter(m => m.tool_call_id === old.id), [stored]);
    assert.deepEqual(effects, [fresh.id]);
    assert.equal(result.result.new_messages.filter(m => m.tool_call_id === fresh.id).length, 1);
    assert.ok(checkpoints.length > 0 && checkpoints.every(items => items.every(m => m.tool_call_id !== old.id)));
});

for (const trailingUser of [false, true]) {
    test("Pi samples the persisted tool result once with a " + (trailingUser ? "user" : "tool") + " tail", async () => {
        const makeCall = (id, path) => ({ id, name: "read", args: { path }, surface: "function", raw_arguments: null });
        const oldCall = makeCall("old", "old.txt");
        const newCall = makeCall("new", "new.txt");
        const persisted = { call_id: oldCall.id, ok: true, output: "test result", error: null,
            content: [], metadata: { already_saved: true } };
        const history = [message("User", "read"), toolReply(oldCall).messages[0],
            canonical("Tool", { ToolResult: { result: persisted } }, "tool")];
        if (trailingUser) history.push(message("User", "continue"));
        const initial = structuredClone(history);
        const tool = { name: "read", description: "Read a file",
            input_schema: { type: "object", properties: { path: { type: "string" } }, required: ["path"] } };
        const results = (rows) => rows.flatMap(row => row.parts.flatMap(({ payload }) =>
            payload.ToolResult ? [payload.ToolResult.result] : []));
        const read = checkpointedRead();
        const samples = [], order = [];
        const output = await workflow({
            task: { cwd: "/work", text: "continue" }, history,
            runtime: { instructions: [], model_ref: request.model, reasoning: request.reasoning },
        }, {
            signal: new AbortController().signal,
            async hostCall(method, params) {
                if (method === "host.events.emit") return {};
                if (method === "host.context.build") return { chunks: [] };
                if (method === "host.tools.select") return { output: { tools: [tool] } };
                if (method === "host.context.prepare") return { output: { changed: false }, target: null };
                if (method === "host.model.stream.start") {
                    samples.push(structuredClone(params.request.messages));
                    order.push("sample");
                    return { stream_id: String(samples.length) };
                }
                if (method === "host.model.stream.next")
                    return { type: "response", response: samples.length === 1 ? toolReply(newCall) : reply("done") };
                if (method === "host.history.checkpoint")
                    return read.checkpoint(params, bindings => { if (bindings.length) order.push("bind"); });
                if (method === "host.tools.execute")
                    return read.execute(params, call => { assert.deepEqual(call, newCall); order.push("execute"); });
                throw new Error(method);
            },
        });
        assert.equal(output.status, "success", JSON.stringify(output.failure));
        assert.equal(output.result.output.text, "done");
        assert.deepEqual(order, ["sample", "bind", "execute", "sample"]);
        assert.deepEqual(history, initial);
        assert.deepEqual(samples[0], initial);
        assert.deepEqual(results(samples[1]).map(({ call_id, output }) => [call_id, output]),
            [["old", "test result"], ["new", "test result"]]);
        assert.deepEqual(results(output.result.new_messages).map(({ call_id, output }) => [call_id, output]),
            [["new", "test result"]]);
    });
}

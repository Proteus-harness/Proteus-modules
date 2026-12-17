import { test } from "node:test";
import assert from "node:assert/strict";
import { sharedContextHook, stockOutputOnlyContextHook } from "../shared-context.mjs";

const feature = "hook_shared_context_messages_v1";
const ref = { id: "r1", parts: [{ text: "original" }] };
const payload = () => ({ attribution: { execution_id: "one" }, event: {
    event: "before_context", input: { messages: [structuredClone(ref)], request: { messages: ["distinct template"] } },
    output: { changed: false, messages: [], metadata: { keep: true } }, target: null,
}, reuse_input_messages: true });
function bind(host_features) {
    return sharedContextHook({ host_features }, {
        manifest: { module_features: ["other"] }, invoke(method, params) { return params; },
    });
}
test("opt in only on negotiation; legacy payload is delivered unchanged", () => {
    const p = payload(); delete p.reuse_input_messages;
    p.event.output.changed = true;
    p.event.output.messages = [{ id: "earlier hook" }];
    for (const features of [[], [feature]]) {
        const hook = bind(features);
        assert.deepEqual(hook.manifest.module_features, ["other", ...features]);
        assert.equal(hook.invoke("hook.invoke", p), p);
    }
});
test("shared transport restores the exact legacy input including independent nested rows", () => {
    const p = payload(), ordinary = structuredClone(p);
    delete ordinary.reuse_input_messages;
    ordinary.event.output.messages = [structuredClone(ref)];
    const restored = bind([feature]).invoke("hook.invoke", p);
    assert.deepEqual(restored, ordinary);
    restored.event.output.messages[0].parts[0].text = "changed";
    assert.equal(restored.event.input.messages[0].parts[0].text, "original");
    assert.deepEqual(p.event.output.messages, []);
});
test("reject unsupported flags and contradictory compact frames instead of invoking the hook", () => {
    const compact = payload();
    assert.throws(() => bind([]).invoke("hook.invoke", compact), /reuse_input_messages/);
    assert.throws(() => bind([feature]).invoke("other", compact), /reuse_input_messages/);
    for (const invalid of [p => { p.reuse_input_messages = false; }, p => { p.reuse_input_messages = 1; },
        p => { p.event.event = "after_tool"; }, p => { p.event.output.changed = true; },
        p => { delete p.event.output.changed; }, p => { p.event.output.messages = [ref]; },
        p => { delete p.event.output.messages; }, p => { p.event.input.messages = []; },
        p => { delete p.event.input.messages; }]) {
        const p = payload(); invalid(p);
        assert.throws(() => bind([feature]).invoke("hook.invoke", p), /reuse_input_messages/);
    }
});

test("installed output-only compaction can adopt the parsed messages without changing the response", () => {
    const p = payload();
    const handler = {
        manifest: { module_features: [] },
        invoke(method, { event: { output } }) {
            return { result: { action: "context_preparation", output } };
        },
    };
    const binding = { host_features: [feature] };
    const ordinary = sharedContextHook(binding, handler).invoke("hook.invoke", p);
    const compact = stockOutputOnlyContextHook(binding, handler);
    const response = compact.invoke("hook.invoke", p);
    assert.deepEqual(response, ordinary);
    assert.equal(response.result.output.messages, p.event.input.messages);
    assert.notEqual(ordinary.result.output.messages, p.event.input.messages);
    assert.deepEqual(p.event.output.messages, []);
    assert.throws(() => compact.invoke("other", p), /reuse_input_messages/);
    assert.throws(() => stockOutputOnlyContextHook({ host_features: [] }, handler)
        .invoke("hook.invoke", p), /reuse_input_messages/);
});

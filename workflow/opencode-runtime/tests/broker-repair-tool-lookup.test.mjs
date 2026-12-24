import test from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";

const effectDouble = `
const wrap = value => ({ *[Symbol.iterator]() { return value; } });
const complete = gen => {
    let state = gen.next();
    while (!state.done) state = gen.next(state.value);
    return state.value;
};
export const Effect = {
    scoped: value => value, succeed: wrap, sync: fn => wrap(fn()),
    gen: fn => wrap(complete(fn())),
    runPromise: async value => complete(value[Symbol.iterator]()),
};
`;
const repairDouble = `
export const Plugin = {
    effect(ctx) {
        return ctx.tool.hook("execute.before", function* (event) {
            const [spec] = yield* ctx.tool.list();
            event.input = { ...event.input, selected: spec?.input.label ?? null };
        });
    }
};
`;
const hook = registerHooks({
    resolve(specifier, context, next) {
        if (context.parentURL?.endsWith("/opencode-runtime/repair.mjs")
            || context.parentURL?.endsWith("/opencode-runtime/plugin-hooks.mjs")) {
            const module = specifier === "effect" ? effectDouble
                : specifier === "@opencode/core/plugin/tool-input-repair" ? repairDouble : undefined;
            if (module) return { url: "data:text/javascript," + encodeURIComponent(module), shortCircuit: true };
        }
        return next(specifier, context);
    },
});
const { repairBrokerCalls } = await import("../repair.mjs");
hook.deregister();

test("OpenCode batch repair reads its selected inventory once and preserves first match", async t => {
    let reads = 0;
    const make = (name, label) => ({ get name() { reads++; return name; }, input_schema: { label } });
    const specs = Array.from({ length: 4096 }, (_, index) => make(`tool-${index}`, index));
    specs.push(make("tool-4095", "later duplicate"));
    const calls = Array.from({ length: 256 }, (_, index) => ({
        id: String(index), name: index % 16 === 0 ? "missing" : "tool-4095",
        args: { value: index }, raw_arguments: null,
    }));
    const repaired = await repairBrokerCalls(calls, specs, new AbortController().signal);
    assert.deepEqual(repaired.map(row => row.args), calls.map(row => ({
        value: row.args.value, selected: row.name === "missing" ? null : 4095,
    })));
    assert.deepEqual(repaired.map(row => JSON.parse(row.raw_arguments)), repaired.map(row => row.args));
    assert.deepEqual(repaired.map(row => row.id), calls.map(row => row.id));
    t.diagnostic(`tool name reads across whole repair batch: ${reads}`);
    assert.ok(reads <= specs.length + 2 * calls.length);
});

import { Effect } from "effect";
import { Plugin as InputRepair } from "@opencode/core/plugin/tool-input-repair";
import { beforeExecute } from "./plugin-hooks.mjs";

// The native hook must run before Core validates a workflow's execution call.
// It has only the selected schemas; there are no tool/session host capabilities.
export async function repairNativeCall(call, specs, signal) {
    const input = call.raw_arguments == null ? call.args : JSON.parse(call.raw_arguments);
    const event = { tool: call.name, input };
    const hooks = [];
    const ctx = { tool: {
        hook: beforeExecute(hooks),
        // The pinned repair plugin only looks up the first exact tool ID.
        list: () => {
            const spec = specs.find(spec => spec.name === event.tool);
            return Effect.succeed(spec ? [{ id: spec.name, name: spec.name, description: spec.description, input: spec.input_schema }] : []);
        },
    } };
    await Effect.runPromise(Effect.scoped(Effect.gen(function* () {
        yield* InputRepair.effect(ctx);
        for (const hook of hooks) yield* hook(event);
    })), { signal });
    return { ...call, args: event.input, raw_arguments: JSON.stringify(event.input) };
}

// Broker requests contain only detached JSON. Register once for a large
// batch. The workflow keeps smaller batches on its per-call path.
export function repairBrokerCalls(calls, specs, signal) {
    const hooks = [];
    let event;
    const ctx = { tool: {
        hook: beforeExecute(hooks),
        list: () => {
            const spec = specs.find(spec => spec.name === event.tool);
            return Effect.succeed(spec ? [{ id: spec.name, name: spec.name, description: spec.description, input: spec.input_schema }] : []);
        },
    } };
    return Effect.runPromise(Effect.scoped(Effect.gen(function* () {
        yield* InputRepair.effect(ctx);
        const repaired = [];
        for (const call of calls) {
            event = { tool: call.name, input: call.raw_arguments == null ? call.args : JSON.parse(call.raw_arguments) };
            for (const hook of hooks) yield* hook(event);
            repaired.push({ ...call, args: event.input, raw_arguments: JSON.stringify(event.input) });
        }
        return repaired;
    })), { signal });
}

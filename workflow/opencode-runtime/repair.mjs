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

import { nativeModelRef } from "./native-identity.mjs";
import { Effect } from "effect";
import { make } from "@opencode/core/session/system-prompt";
import { Plugins } from "@opencode/core/plugin/optimize";
import { contextSession } from "./plugin-hooks.mjs";

export async function nativeSystemPrompt(model, toolNames, agentSystem) {
    const callbacks = [];
    const event = {
        agent: "build", model: nativeModelRef(model),
        tools: Object.fromEntries(toolNames.map(name => [name, {}])),
        system: [{ text: agentSystem ?? make(toolNames) }],
    };
    const ctx = {
        model: { list: () => Effect.succeed({ data: [] }) },
        agent: { get: () => Effect.succeed({ data: { system: agentSystem } }) },
        session: contextSession(callbacks),
    };
    return Effect.runPromise(Effect.scoped(Effect.gen(function* () {
        for (const plugin of Plugins) yield* plugin.effect(ctx);
        for (const callback of callbacks) yield* callback(event);
        return event.system.map(part => part.text).join("\n\n");
    })));
}

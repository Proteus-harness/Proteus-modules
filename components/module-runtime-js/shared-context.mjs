// Opt-in adapter for JSON-line compactors; ordinary hook/v1 payloads are unchanged.
const feature = "hook_shared_context_messages_v1";

export function sharedContextHook(binding, hook) {
    return restoreContextHook(binding, hook, messages => structuredClone(messages));
}

// Used only by installed stock handlers that consume output.messages and
// never read or return input.messages.
export function stockOutputOnlyContextHook(binding, hook) {
    return restoreContextHook(binding, hook, messages => messages);
}

function restoreContextHook(binding, hook, restoreMessages) {
    const enabled = binding.host_features.includes(feature);
    return {
        manifest: enabled ? { ...hook.manifest, module_features: [...hook.manifest.module_features, feature] } : hook.manifest,
        invoke(method, params, invocation) {
            if (!Object.hasOwn(params ?? {}, "reuse_input_messages")) return hook.invoke(method, params, invocation);
            const { reuse_input_messages, ...rest } = params;
            const { event } = rest;
            if (!enabled || reuse_input_messages !== true || method !== "hook.invoke" || event?.event !== "before_context"
                || event.output?.changed !== false || !Array.isArray(event.output.messages) || event.output.messages.length !== 0
                || !Array.isArray(event.input?.messages) || event.input.messages.length === 0) {
                throw new Error("Invalid or unnegotiated reuse_input_messages");
            }
            const output = { ...event.output, messages: restoreMessages(event.input.messages) };
            return hook.invoke(method, { ...rest, event: { ...event, output } }, invocation);
        },
    };
}

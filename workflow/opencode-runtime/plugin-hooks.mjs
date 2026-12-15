import { Effect } from "effect";

// Only registration is shared. Each invocation keeps its own list and runs it in its own scope.
function register(phase, callbacks) {
    const hook = (name, callback) => Effect.sync(() => { if (name === phase) callbacks.push(callback); });
    return hook;
}

export const contextSession = callbacks => ({ hook: register("context", callbacks) });
export const beforeExecute = callbacks => register("execute.before", callbacks);

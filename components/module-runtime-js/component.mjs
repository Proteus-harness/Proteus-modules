import { Console } from "node:console";

function object(value, required, optional = []) {
    if (!value || typeof value !== "object" || Array.isArray(value)) throw new Error("Expected an object");
    if (required.some(key => !(key in value)) || Object.keys(value).some(key => !required.includes(key) && !optional.includes(key))) {
        throw new Error("Unexpected or missing protocol fields");
    }
    return value;
}

// The Component protocol ends a frame only at LF. readline also splits
// U+2028 and U+2029, which are valid unescaped characters in JSON strings.
async function* frameLines(input) {
    const pieces = [];
    for await (const chunk of input.setEncoding("utf8")) {
        let start = 0;
        for (let end = chunk.indexOf("\n"); end !== -1; end = chunk.indexOf("\n", start)) {
            const suffix = chunk.slice(start, end);
            let line = suffix;
            if (pieces.length) {
                pieces.push(suffix);
                line = pieces.join("");
                pieces.length = 0;
            }
            yield line.endsWith("\r") ? line.slice(0, -1) : line;
            start = end + 1;
        }
        if (start < chunk.length) pieces.push(chunk.slice(start));
    }
    if (pieces.length) {
        const line = pieces.join("");
        yield line.endsWith("\r") ? line.slice(0, -1) : line;
    }
}

export async function runComponent(factory) {
    globalThis.console = new Console({ stdout: process.stderr, stderr: process.stderr });
    const encode = frame => `${JSON.stringify({ jsonrpc: "2.0", ...frame })}\n`;
    const send = frame => { if (!outputClosed) return write(encode(frame)); };
    function rpcError(error, code) {
        const data = error?.data;
        return { code, message: String(error?.message ?? error), ...(data === undefined ? {} : { data }) };
    }
    const failure = (id, error, code) => send({ id, error: rpcError(error, code) });
    function terminal(id, build, canceled = false) {
        if (outputClosed) return;
        let line;
        try {
            line = encode({ id, ...build() });
            // Undefined, functions and symbols can disappear without a throw.
            if (line === encode({ id })) throw new TypeError("Missing terminal payload");
        } catch {
            // An adapter's value must not take down other invocations. Encode
            // the fallback before writing so only one response reaches stdout.
            const error = canceled ? { code: -32800, message: "canceled" }
                : { code: -32603, message: "Component invocation response is not JSON-serializable" };
            line = encode({ id, error });
        }
        write(line);
    }
    const exports = new Map();
    const active = new Map();
    let outputClosed = false;
    // Losing the peer's output pipe is terminal, but the active adapters
    // still need the same stop signal as they receive on input EOF.
    function stopActive(reason) {
        for (const controller of active.values()) controller.abort(reason);
    }
    function outputFailed(error) {
        if (outputClosed) return;
        outputClosed = true;
        if (error.code !== "EPIPE") {
            process.exitCode = 1;
            console.error(error);
        }
        stopActive(new Error("Component stdout failed", { cause: error }));
        process.stdout.destroy();
        process.stdin.destroy();
    }
    process.stdout.on("error", outputFailed);
    const write = line => { if (!outputClosed) return process.stdout.write(line); };
    // A canceled callback retains only a null marker until its one late reply.
    const callbacks = new Map();
    let generation;
    let hostIdPattern;
    let sequence = 0;
    let ready = false;
    const hostId = id => {
        if (typeof id !== "string" || !(hostIdPattern ??= new RegExp(`^h:${generation}:[1-9]\\d*$`)).test(id)) {
            throw new Error("Invalid invocation id");
        }
    };
    const keyOf = ref => `${ref.slot}/${ref.module_id}`;
    function takeCallback(id) {
        const waiter = callbacks.get(id);
        if (!callbacks.delete(id)) throw new Error("Unmatched callback response");
        waiter?.cleanup();
        return waiter;
    }
    function hostCall(invocationId, signal, method, params) {
        signal.throwIfAborted();
        const id = `m:${generation}:${++sequence}`;
        return new Promise((resolve, reject) => {
            const canceled = () => { callbacks.set(id, null); reject(signal.reason); };
            signal.addEventListener("abort", canceled, { once: true });
            callbacks.set(id, { resolve, reject, cleanup: () => signal.removeEventListener("abort", canceled) });
            let line;
            try {
                line = encode({ id, method, params: { invocation_id: invocationId, params } });
            } catch (error) {
                try { if (callbacks.get(id)) takeCallback(id); }
                finally { throw error; }
            }
            write(line);
        });
    }
    async function initialize(request) {
        const params = object(request.params, ["protocol_version", "component_id", "exports"], ["_meta"]);
        if (params.protocol_version !== "proteus.component/v1") throw new Error("Only component protocol v1 is supported");
        generation = /^h:(0|[1-9]\d*):0$/.exec(request.id)?.[1];
        if (generation === undefined || typeof params.component_id !== "string" || !params.component_id.trim()) throw new Error("Invalid component identity");
        if (!Array.isArray(params.exports) || !params.exports.length) throw new Error("Explicit exports are required");
        for (const binding of params.exports) {
            object(binding, ["slot", "module_id", "contract_version", "composition", "module_config", "host_features"]);
            if (!Array.isArray(binding.host_features) || new Set(binding.host_features).size !== binding.host_features.length) throw new Error("Invalid host features");
            const key = keyOf(binding);
            if (exports.has(key)) throw new Error("Duplicate export");
            const handler = await factory(binding);
            if (keyOf(handler.manifest) !== key || handler.manifest.contract_version !== binding.contract_version || handler.manifest.composition !== binding.composition) throw new Error("Export manifest mismatch");
            exports.set(key, handler);
        }
        ready = true;
        send({ id: request.id, result: { protocol_version: "proteus.component/v1", component_id: params.component_id, exports: [...exports.values()].map(handler => handler.manifest) } });
    }
    function invoke({ id, method, params: envelope }) {
        hostId(id);
        if (active.has(id)) throw new Error("Duplicate active invocation");
        const params = object(envelope, ["export", "lineage", "params"]);
        object(params.export, ["slot", "module_id"]);
        const handler = exports.get(keyOf(params.export));
        if (!handler) throw new Error("Unconfigured export");
        const lineage = object(params.lineage, ["root_invocation_id", "parent_invocation_id", "depth"]);
        hostId(lineage.root_invocation_id);
        if (!Number.isSafeInteger(lineage.depth) || lineage.depth < 0) throw new Error("Invalid lineage depth");
        if (lineage.depth === 0) {
            if (lineage.root_invocation_id !== id || lineage.parent_invocation_id !== null) throw new Error("Invalid root lineage");
        } else hostId(lineage.parent_invocation_id);
        const controller = new AbortController();
        active.set(id, controller);
        const context = { signal: controller.signal, invocationId: id,
            hostCall: (callback, args) => hostCall(id, controller.signal, callback, args) };
        // Only the initial microtask needs the payload. A pending callback
        // must not pin the whole request after the handler releases it.
        Promise.resolve(params.params).then(payload => handler.invoke(method, payload, context)).then(
            result => {
                if (!controller.signal.aborted) return terminal(id, () => ({ result }));
                // Some handlers cannot stop an in-flight read. The host
                // already canceled it; do not encode a potentially large reply.
                terminal(id, () => ({ error: rpcError(controller.signal.reason, -32800) }), true);
            },
            error => {
                const canceled = controller.signal.aborted;
                terminal(id, () => ({ error: rpcError(error, canceled ? -32800 : -32000) }), canceled);
            },
        ).finally(() => active.delete(id));
    }
    const iterator = frameLines(process.stdin);
    try {
        while (!outputClosed) {
            let item = await iterator.next();
            if (item.done || outputClosed) break;
            let request;
            try {
                request = JSON.parse(item.value);
                if (request.jsonrpc !== "2.0") throw new Error("jsonrpc must be 2.0");
                if (ready && ("result" in request || "error" in request)) {
                    object(request, ["jsonrpc", "id", "result" in request ? "result" : "error"]);
                    const waiter = takeCallback(request.id);
                    if (waiter === null) continue;
                    if (request.error) {
                        const error = new Error(request.error.message);
                        error.data = request.error.data;
                        waiter.reject(error);
                    } else waiter.resolve(request.result);
                    continue;
                }
                if (ready && request.method === "$/cancelRequest") {
                    object(request.params, ["invocation_id", "cause"]);
                    hostId(request.params.invocation_id);
                    if (!["user", "timeout", "shutdown"].includes(request.params.cause)) throw new Error("Invalid cancel cause");
                    active.get(request.params.invocation_id)?.abort(new Error(`Invocation canceled: ${request.params.cause}`));
                    continue;
                }
                object(request, ["jsonrpc", "id", "method", "params"]);
                if (!ready) {
                    if (request.method !== "initialize") throw new Error("First request must be initialize");
                    await initialize(request);
                } else invoke(request);
            } catch (error) {
                if (typeof request?.id === "string") failure(request.id, error, -32602);
                else console.error(error);
                if (!ready || typeof request?.id !== "string") { process.exitCode = 1; break; }
            } finally {
                item = undefined;
                request = undefined;
            }
        }
    } catch (error) {
        if (!outputClosed) throw error;
    } finally {
        stopActive(new Error("Component stdin closed"));
        await iterator.return();
    }
}

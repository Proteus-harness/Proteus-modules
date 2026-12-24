// Keep Pi's transport, authentication, GPT tool conversion and usage accounting inside model/v1.
import { randomUUID } from "node:crypto";
import { chatDescriptor, modelManifest } from "../../components/model-runtime-js/descriptor.mjs";
import { createGoQuotaReader } from "../../components/model-runtime-js/opencode-go-quota.mjs";
import { readFile } from "node:fs/promises";
import { setImmediate as yieldIO } from "node:timers/promises";
import { ModelRuntime } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/model-runtime.js";
import {
    createInitialSystemMessage,
    isRetryableAssistantError,
} from "../../tool/pi-tools/node_modules/@earendil-works/pi-ai/dist/index.js";
import { MAX_PROVIDER_ERROR_BODY_CHARS, truncateErrorText } from "../../tool/pi-tools/node_modules/@earendil-works/pi-ai/dist/utils/error-body.js";
import { DEFAULT_AGENT_IDENTITY } from "../../tool/pi-tools/node_modules/@earendil-works/pi-agent-core/dist/agent-loop.js";
import { piModelProjector } from "../../components/pi-runtime-js/messages.mjs";
import { hasVisibleText, reasoningDelta, textDelta } from "../../components/model-runtime-js/visible-delta.mjs";
import { canonicalAnswer } from "./response.mjs";
import { modelEventDelivery } from "../../components/model-runtime-js/event-delivery.mjs";

// Node's module entry point does not run the native CLI's proxy bootstrap.
import undici from "../../tool/pi-tools/node_modules/undici/index.js";
if (process.env.HTTPS_PROXY || process.env.https_proxy || process.env.HTTP_PROXY || process.env.http_proxy) {
    undici.setGlobalDispatcher(new undici.EnvHttpProxyAgent());
}

export { canonicalAnswer };

function descriptor(model) {
    return chatDescriptor("pi_codex", {
        tools: true,
        parallel: true,
        reasoning: model.reasoning,
        image: model.input.includes("image"),
        inputLimit: model.contextWindow,
        outputLimit: model.maxTokens,
    });
}

const historyProjectionBatch = 1024;

async function context(request, model, signal) {
    signal?.throwIfAborted();
    const history = [];
    const project = piModelProjector(model, { omitDisplayOnly: true });
    let visited = 0;
    for (const m of request.messages) {
        if (signal && visited++ === historyProjectionBatch) {
            // A text-only history has no file I/O. Let the component read a
            // queued Stop before projecting more rows or entering the model.
            await yieldIO();
            signal.throwIfAborted();
            visited = 1;
        }
        let localImages;
        // Keep the actual projected block: opaque parts can be omitted from Pi history.
        const native = project(m, (block, path) => {
            (localImages ??= []).push([block, path]);
        });
        if (native === undefined) continue;
        if (native.role === "user" && localImages) {
            for (const [block, path] of localImages) {
                const bytes = await readFile(path, { signal });
                // A read may already have completed when Stop is observed.
                signal?.throwIfAborted();
                block.data = bytes.toString("base64");
            }
        }
        history.push(native);
    }
    const tools = request.tools.map((t) => ({
        name: t.name,
        description: t.description,
        parameters: t.input_schema,
        constrainedSampling: t.metadata?.["pi/constrained_sampling"] ?? {
            type: "json_schema",
            strict: t.surface.strict ? "require" : "prefer",
        },
    }));
    const systemPrompt = request.instructions.map((i) => i.text).join("\n\n");
    const initial = createInitialSystemMessage(systemPrompt, tools);
    // The projected history is private; reuse it for Pi's optional leading message.
    if (initial) history.unshift(initial);
    return { messages: history };
}

const transportCodes = new Set([
    "UND_ERR_SOCKET",
    "UND_ERR_CONNECT_TIMEOUT",
    "UND_ERR_HEADERS_TIMEOUT",
    "UND_ERR_BODY_TIMEOUT",
    "ECONNRESET",
    "ECONNREFUSED",
    "ETIMEDOUT",
    "EPIPE",
    "EAI_AGAIN",
    "ERR_STREAM_PREMATURE_CLOSE",
]);

// These fixed identifiers are ASCII word tokens; match the same whole tokens as cause.code.
const transportCodeInMessage = new RegExp(`\\b(?:${[...transportCodes].join("|")})\\b`);

export function modelFailure(error, { signal, started = false, nativeMessage } = {}) {
    const message = String(nativeMessage?.errorMessage ?? error?.message ?? error);
    let kind = "other";
    if (signal?.aborted || nativeMessage?.stopReason === "aborted" || error?.name === "AbortError") {
        kind = "interrupted";
    } else {
        // Pi preserves the deepest transport cause code in the native display
        // message. Its classifier first rejects known subscription/quota errors.
        const retryable = isRetryableAssistantError({ stopReason: "error", errorMessage: message });
        const terminal = /\b(?:401|403|authentication|unauthorized|forbidden|invalid[_ ]api[_ ]key)\b/i.test(
            message,
        );
        let transport = transportCodeInMessage.test(message);
        let cause = error;
        for (let depth = 0; cause && depth < 6; depth++, cause = cause.cause) {
            if (typeof cause.code === "string" && transportCodes.has(cause.code)) transport = true;
        }
        // The SDK emits exact native sentinels for incomplete streams and
        // OpenAI-compatible network_error finishes without an OS error code.
        const nativeTransport =
            nativeMessage?.stopReason === "error" &&
            ((nativeMessage.api === "openai-completions" && message === "Provider finish_reason: network_error") ||
                /^(?:stream ended without finish_reason|OpenAI Responses stream ended without a stop reason|stream ended before a terminal response event|stream disconnected before completion(?::.*)?)$/i.test(message));
        if (retryable && !terminal && (nativeTransport || transport)) {
            kind = started ? "stream_disconnected" : { retryable: { retry_delay_ms: null } };
        }
    }
    // The native body cap does not cover an error with the body already in its
    // message. Keep the full diagnostic for classification, not for RPC/journal.
    const limit = MAX_PROVIDER_ERROR_BODY_CHARS;
    if (message.length <= limit) return { kind, message, completed_messages: [] };
    const last = message.charCodeAt(limit - 1), next = message.charCodeAt(limit);
    const splitsPair = last >= 0xd800 && last <= 0xdbff && next >= 0xdc00 && next <= 0xdfff;
    return { kind, message: truncateErrorText(message, limit - Number(splitsPair)), completed_messages: [] };
}

// Core's display_text and reasoning_text share join_visible_parts: discard
// wholly blank blocks, preserve whitespace of visible blocks, separate with LF.
class VisibleDeltas {
    // An index holds its leading whitespace or true once visible, never both.
    blocks = new Map();
    separator = "";
    #openBlocks;
    #latestShown = -1;

    #show(index, text) {
        if (index > this.#latestShown) this.#latestShown = index;
        const delta = this.separator + text;
        this.blocks.set(index, true);
        this.separator = "\n";
        return delta;
    }

    push(index, delta) {
        const prefix = this.blocks.get(index) ?? "";
        if (prefix === true) return delta;
        if (!hasVisibleText(delta)) {
            this.blocks.set(index, prefix + delta);
            return undefined;
        }
        return this.#show(index, prefix + delta);
    }

    startBlock(index) {
        (this.#openBlocks ??= new Set()).add(index);
    }

    finishBlock(index, finalText) {
        this.discard(index);
        if (this.blocks.get(index) === true) return undefined;
        // An end packet can replace unseen whitespace, but can't insert text
        // before a shown block or between another open item's deltas.
        if (this.#openBlocks?.size || index < this.#latestShown) return undefined;
        if (typeof finalText === "string" && hasVisibleText(finalText))
            return this.#show(index, finalText);
        return undefined;
    }

    discard(index) {
        this.#openBlocks?.delete(index);
        if (typeof this.blocks.get(index) === "string") this.blocks.delete(index);
    }
}

// End the worker's wait independently of the native producer's cleanup.
async function waitForTerminal(stream, signal) {
    signal?.throwIfAborted();
    const result = stream.result();
    if (!signal) return result;
    const { promise, reject } = Promise.withResolvers();
    const abort = () => reject(signal.reason);
    signal.addEventListener("abort", abort, { once: true });
    try {
        if (signal.aborted) abort();
        // Keep rejection observed if the provider reports a late failure.
        return await Promise.race([result, promise]);
    } finally {
        signal.removeEventListener("abort", abort);
    }
}

export function modelExport(binding) {
    if (
        binding.module_id !== "pi_codex" ||
        binding.contract_version !== "v1" ||
        Object.keys(binding.module_config).length !== 1 ||
        typeof binding.module_config.implementation !== "string"
    )
        throw new Error("Invalid Pi model configuration");
    let ready;
    const goQuota = binding.module_config.implementation === "opencode-go"
        ? createGoQuotaReader(credential => credential?.auth?.apiKey) : null;
    return {
        manifest: modelManifest("pi_codex", goQuota ? ["model.quota.v1"] : [], null),
        async invoke(method, params, { signal, hostCall }) {
            // Start only for a real caller, and reuse the shared attempt.
            // A failed startup reaches its callers without poisoning later ones.
            const runtime = await (ready ??= ModelRuntime.create({ modelsPath: null, allowModelNetwork: false })
                .catch(error => {
                    ready = undefined;
                    throw error;
                }));
            if (method === "quota") {
                if (!goQuota) throw new Error("Quota discovery is unsupported by this Pi provider");
                return goQuota(() => runtime.getAuth("opencode-go", { signal }), signal);
            }
            const ref = method === "describe" ? params.model : params.request?.model;
            const model = ref && runtime.getModel(binding.module_config.implementation, ref.model);
            if (!model) throw new Error("Pi model unavailable: " + ref?.model);
            if (method === "describe") return descriptor(model);
            if (method !== "stream") throw new Error("Unsupported Pi model operation " + method);
            const r = params.request,
                id = randomUUID();
            const delivery = modelEventDelivery(hostCall);
            const providerAbort = new AbortController();
            let started = false;
            let nativeMessage;
            try {
                if (r.operation !== undefined && r.operation !== "Complete")
                    throw new Error("Pi provider bridge does not support native model compaction");
                if (!["None", "Auto"].includes(r.tool_choice)) throw new Error("Unsupported Pi tool choice");
                const input = await context(r, model, signal);
                signal?.throwIfAborted();
                const stream = runtime.streamSimple(model, input, {
                    signal: signal ? AbortSignal.any([signal, providerAbort.signal]) : providerAbort.signal,
                    reasoning: r.reasoning.effort,
                    toolChoice: r.tool_choice === "None" ? "none" : undefined,
                    // Core's canonical request defaults to temperature=0. Go's GPT
                    // models reject that field; use Pi's native model defaults.
                    temperature: goQuota ? undefined : (r.sampling.temperature ?? undefined),
                    samplingParams: goQuota || r.sampling.top_p == null ? undefined : { top_p: r.sampling.top_p },
                    maxTokens:
                        r.limits.max_output_tokens != null && r.limits.max_output_tokens < model.maxTokens
                            ? r.limits.max_output_tokens
                            : undefined,
                    transport: "auto",
                    identity: DEFAULT_AGENT_IDENTITY,
                    sessionId: r.cache.routing_key ?? undefined,
                    cacheRetention: r.cache.cache_context ? undefined : "none",
                });
                let visibleText, visibleThinking;
                for await (const e of stream) {
                    // The SDK can yield an event that was queued before Stop.
                    // Do not send it after the caller has canceled.
                    signal?.throwIfAborted();
                    if (e.type === "start") started = true;
                    if (!params.stream) continue;
                    let event;
                    if (e.type === "text_start") {
                        (visibleText ??= new VisibleDeltas()).startBlock(e.contentIndex);
                    } else if (e.type === "text_delta") {
                        visibleText ??= new VisibleDeltas();
                        visibleText.startBlock(e.contentIndex);
                        const text = visibleText.push(e.contentIndex, e.delta);
                        if (text !== undefined) event = textDelta(id, text);
                    } else if (e.type === "text_end") {
                        const text = (visibleText ??= new VisibleDeltas()).finishBlock(e.contentIndex, e.content);
                        if (text !== undefined) event = textDelta(id, text);
                    } else if (e.type === "thinking_start" || e.type === "thinking_delta" || e.type === "thinking_end") {
                        const block = e.partial?.content?.[e.contentIndex];
                        if (block?.type === "thinking" && !block.redacted) {
                            visibleThinking ??= new VisibleDeltas();
                            let text;
                            if (e.type === "thinking_end") {
                                // The readable block is also the terminal DTO's
                                // text source. Never use the opaque signature.
                                text = visibleThinking.finishBlock(e.contentIndex, block.thinking);
                            } else {
                                visibleThinking.startBlock(e.contentIndex);
                                if (e.type === "thinking_delta") text = visibleThinking.push(e.contentIndex, e.delta);
                            }
                            if (text !== undefined) event = reasoningDelta(id, text);
                        } else if (e.type === "thinking_end") visibleThinking?.discard(e.contentIndex);
                    }
                    if (event) {
                        try {
                            await delivery.emit(event);
                        } catch (error) {
                            // Returning the iterator does not stop Pi's producer.
                            // Stop only this request, without masking the callback failure.
                            providerAbort.abort();
                            throw error;
                        }
                    }
                }
                const message = await waitForTerminal(stream, signal);
                nativeMessage = message;
                if (message.stopReason === "error" || message.stopReason === "aborted")
                    throw new Error(message.errorMessage ?? message.stopReason);
                // The provider may finish successfully after our caller
                // stopped waiting. Do not canonicalize or publish that reply.
                signal?.throwIfAborted();
                return {
                    event_count: delivery.count,
                    terminal: { kind: "response", response: canonicalAnswer(message, id) },
                };
            } catch (error) {
                // Leaving Pi's iterator does not stop its producer. Cancel an unfinished
                // stream without converting the original delivery error into caller abort.
                if (nativeMessage === undefined) providerAbort.abort();
                return {
                    event_count: delivery.count,
                    terminal: {
                        kind: "stream_error",
                        failure: modelFailure(error, { signal, started, nativeMessage }),
                    },
                };
            }
        },
    };
}

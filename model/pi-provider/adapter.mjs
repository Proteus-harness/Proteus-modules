// Keep Pi's transport, authentication, GPT tool conversion and usage accounting inside model/v1.
import { randomUUID } from "node:crypto";
import { chatDescriptor, modelManifest } from "../../components/model-runtime-js/descriptor.mjs";
import { createGoQuotaReader } from "../../components/model-runtime-js/opencode-go-quota.mjs";
import { readFile } from "node:fs/promises";
import { ModelRuntime } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/model-runtime.js";
import {
    createInitialSystemMessage,
    normalizeContext,
    isRetryableAssistantError,
} from "../../tool/pi-tools/node_modules/@earendil-works/pi-ai/dist/index.js";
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

async function context(request, model) {
    const history = [];
    const project = piModelProjector(model);
    for (const m of request.messages) {
        let localImages;
        // Keep the actual projected block: opaque parts can be omitted from Pi history.
        const native = project(m, (block, path) => {
            (localImages ??= []).push([block, path]);
        });
        if (native.role === "user" && localImages) {
            for (const [block, path] of localImages) block.data = (await readFile(path)).toString("base64");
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
    return normalizeContext({ messages: history });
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
        // A socket can also close cleanly at HTTP level, leaving the provider
        // parser without a protocol terminator and without an OS error code.
        const prematureEnd =
            nativeMessage?.stopReason === "error" &&
            /^(?:stream ended without finish_reason|OpenAI Responses stream ended without a stop reason|stream ended before a terminal response event|stream disconnected before completion(?::.*)?)$/i.test(message);
        if (retryable && !terminal && (prematureEnd || transport)) {
            kind = started ? "stream_disconnected" : { retryable: { retry_delay_ms: null } };
        }
    }
    return { kind, message, completed_messages: [] };
}

// Core's display_text and reasoning_text share join_visible_parts: discard
// wholly blank blocks, preserve whitespace of visible blocks, separate with LF.
class VisibleDeltas {
    // An index holds its leading whitespace or true once visible, never both.
    blocks = new Map();
    separator = "";

    push(index, delta) {
        const prefix = this.blocks.get(index) ?? "";
        if (prefix === true) return delta;
        if (!hasVisibleText(delta)) {
            this.blocks.set(index, prefix + delta);
            return undefined;
        }
        const text = this.separator + prefix + delta;
        this.blocks.set(index, true);
        this.separator = "\n";
        return text;
    }

    end(index) { if (typeof this.blocks.get(index) === "string") this.blocks.delete(index); }
}

export function modelExport(binding) {
    if (
        binding.module_id !== "pi_codex" ||
        binding.contract_version !== "v1" ||
        Object.keys(binding.module_config).length !== 1 ||
        typeof binding.module_config.implementation !== "string"
    )
        throw new Error("Invalid Pi model configuration");
    const ready = ModelRuntime.create({ modelsPath: null, allowModelNetwork: false });
    const goQuota = binding.module_config.implementation === "opencode-go"
        ? createGoQuotaReader(credential => credential?.auth?.apiKey) : null;
    return {
        manifest: modelManifest("pi_codex", goQuota ? ["model.quota.v1"] : [], null),
        async invoke(method, params, { signal, hostCall }) {
            const runtime = await ready;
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
            let started = false;
            let nativeMessage;
            try {
                if (r.operation !== undefined && r.operation !== "Complete")
                    throw new Error("Pi provider bridge does not support native model compaction");
                if (!["None", "Auto"].includes(r.tool_choice)) throw new Error("Unsupported Pi tool choice");
                const stream = runtime.streamSimple(model, await context(r, model), {
                    signal,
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
                    if (e.type === "start") started = true;
                    if (!params.stream) continue;
                    let event;
                    if (e.type === "text_delta") {
                        const text = (visibleText ??= new VisibleDeltas()).push(e.contentIndex, e.delta);
                        if (text !== undefined) event = textDelta(id, text);
                    } else if (e.type === "text_end") visibleText?.end(e.contentIndex);
                    else if (e.type === "thinking_delta") {
                        const block = e.partial?.content?.[e.contentIndex];
                        if (block?.type === "thinking" && !block.redacted) {
                            const text = (visibleThinking ??= new VisibleDeltas()).push(e.contentIndex, e.delta);
                            if (text !== undefined) event = reasoningDelta(id, text);
                        }
                    } else if (e.type === "thinking_end") visibleThinking?.end(e.contentIndex);
                    if (event) await delivery.emit(event);
                }
                const message = await stream.result();
                nativeMessage = message;
                if (message.stopReason === "error" || message.stopReason === "aborted")
                    throw new Error(message.errorMessage ?? message.stopReason);
                return {
                    event_count: delivery.count,
                    terminal: { kind: "response", response: canonicalAnswer(message, id) },
                };
            } catch (error) {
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

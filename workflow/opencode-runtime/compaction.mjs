import { fixedManifest } from "./manifest.mjs";
import { randomUUID } from "node:crypto";
import { Effect, Layer, Stream } from "effect";
import { AIError, InvalidRequestError, LLMClient, LLMEvent, LLMRequest } from "@opencode/ai";
import { Service as Compaction, layer as compactionLayer, estimatePrompt } from "@opencode/core/session/compaction";
import { Service as Bus } from "@opencode/core/bus";
import { SessionEvent } from "@opencode/core/session/event";
import { Service as Database } from "@opencode/core/database/database";
import { decodedFunctionCall } from "../../components/model-runtime-js/tool-call.mjs";
import { Service as ModelRequest } from "@opencode/core/session/model-request";
import { Service as Config } from "@opencode/core/config";
import { Plugin as CompactionConfig } from "@opencode/core/config/plugin/compaction";
import { summaryFinish } from "../../components/model-runtime-js/opencode/finish.mjs";
import { toLLMMessages } from "@opencode/core/session/runner/to-llm-message";
import { inlineFileMatch } from "../../components/model-runtime-js/opencode/inline-attachment.mjs";
import { canonical, canonicalMessage, conversationPart, nativeSystemInstruction } from "../../components/module-runtime-js/canonical.mjs";
import { nativeContext, textParts } from "./context-projection.mjs";
import { checkpointInstructions } from "./instructions.mjs";
import { configSchema, validateConfig } from "./compaction-config.mjs";
import { canonicalRoles } from "../../components/model-runtime-js/opencode/roles.mjs";

function canonicalToolResult(part) {
    const value = part.result.value;
    const failed = part.result.type === "error";
    const envelope = failed && value !== null && typeof value === "object"
        && Object.hasOwn(value, "error") && Array.isArray(value.content);
    const blocks = part.result.type === "content" ? value : envelope ? value.content : null;
    let output;
    let error = null;
    let content = [];
    if (blocks !== null) {
        // Only a leading text block can become output without reordering media.
        const leadingText = blocks[0]?.type === "text";
        output = leadingText ? blocks[0].text : "";
        if (leadingText && Array.isArray(blocks)) {
            const end = blocks.length;
            content = new Array(end - 1);
            for (let i = 1; i < end; i++)
                if (i in blocks) content[i - 1] = canonicalToolResultBlock(blocks[i]);
        } else {
            content = (leadingText ? blocks.slice(1) : blocks).map(canonicalToolResultBlock);
        }
        if (failed) error = typeof value.error?.message === "string" ? value.error.message
            : typeof value.error === "string" ? value.error : JSON.stringify(value.error) ?? output;
    } else {
        output = typeof value === "string" ? value : JSON.stringify(value);
        error = failed ? JSON.stringify(value) : null;
    }
    return { ToolResult: { result: { call_id: part.id, ok: !failed, output, content, error, metadata: null } } };
}

function canonicalToolResultBlock(item) {
    if (item.type === "text") return { type: "text", text: item.text };
    const match = item.type === "file" && inlineFileMatch(item.uri);
    if (!match || match[1] !== item.mime || !/^image\//i.test(item.mime)) {
        throw new Error("Unsupported native OpenCode tool-result attachment; expected an inline image");
    }
    return { type: "image", mime_type: item.mime, data: match[2] };
}

function canonicalPrompt(message) {
    const parts = message.content.map(part => {
        if (part.type === "text" || part.type === "reasoning") return { Text: { text: part.text } };
        if (part.type === "tool-call") return { ToolCall: { call: decodedFunctionCall(part.id, part.name, part.input) } };
        if (part.type === "tool-result") return canonicalToolResult(part);
        if (part.type === "media" && part.media.data !== undefined) return { Image: { image: {
            data: part.media.data, mime_type: part.media.mediaType } } };
        throw new Error(`Unsupported upstream compaction prompt content ${part.type}`);
    });
    const role = canonicalRoles[message.role];
    // Keep identity order after validation, even for an empty or sparse vector.
    const id = randomUUID(), firstPartId = randomUUID();
    for (let index = 0; index < parts.length; index++) {
        if (!(index in parts)) continue;
        parts[index] = conversationPart(index === 0 ? firstPartId : randomUUID(), "runtime", parts[index]);
    }
    return canonicalMessage(id, role, parts);
}

/** Run the pinned complete service, redirecting every external effect to Core. */
export async function runNativeCompaction(context, template, config, { hostCall, signal }, reason = "auto") {
    let completed, triggerTokens, callbackFailureData;
    let prepared = false;
    const llm = {
        stream: request => Stream.unwrap(Effect.tryPromise({ try: async () => {
            signal.throwIfAborted();
            // Native compaction may shrink and try again. A later attempt
            // must not report an earlier callback's failure as its own.
            callbackFailureData = undefined;
            const response = await hostCall("host.model.complete", { request: {
                ...template, instructions: request.system.map(part => nativeSystemInstruction(part.text)),
                operation: "Complete",
                messages: request.messages.map(canonicalPrompt), tools: [], tool_choice: "None", response_format: "Text",
                metadata: { ...(template.metadata ?? {}), suppress_stream_deltas: true },
            } });
            signal.throwIfAborted();
            if (response.tool_calls?.length) throw new Error("OpenCode compaction model attempted tool calls");
            const text = response.messages.filter(message => message.role === "Assistant").map(textParts).join("");
            const finish = summaryFinish[response.finish_reason];
            if (!finish) throw new Error(`OpenCode compaction unsupported model finish ${response.finish_reason}`);
            return Stream.fromIterable([LLMEvent.textDelta({ id: "summary", text }), LLMEvent.finish({ reason: { normalized: finish } })]);
        }, catch: error => {
            callbackFailureData = error?.data;
            return callbackFailureData?.kind === "context_window_exceeded" ?
                new AIError({ reason: new InvalidRequestError({ message: error.message, classification: "context-overflow" }) }) :
                { error: { type: "compaction.model-failed", message: error.message ?? String(error) } };
        } })),
        compact: () => Effect.fail({ error: { type: "provider.unsupported-operation",
            message: "Native provider compaction is unavailable through hook/v1 host.model.complete" } }),
    };
    const services = Layer.mergeAll(
        // The hook only consumes the finished summary, not the SDK's event history.
        Layer.succeed(Bus, { publish: (event, data) => Effect.sync(() => {
            if (event === SessionEvent.Compaction.Ended && typeof data.text === "string" && Object.hasOwn(data, "recent"))
                completed = { text: data.text, recent: data.recent };
        }) }),
        Layer.succeed(Database, { db: {} }), Layer.succeed(LLMClient.Service, llm),
        Layer.succeed(ModelRequest, { compaction: input => {
            if (context.model.compaction?.type === "native") return Effect.fail({ error: {
                type: "provider.unsupported-operation",
                message: "Native provider remote compaction is unsupported by hook/v1 host.model.complete; no local summary was substituted",
            } });
            if (!prepared) { prepared = true; triggerTokens = input.inputTokens.measured; }
            return Effect.succeed({ event: {}, options: {}, retry: () => Effect.void,
                request: new LLMRequest({ model: context.model.model, system: input.system, messages: input.messages, tools: [] }) });
        } }),
    );
    const configService = { entries: () => Effect.succeed([{ type: "document", info: { compaction: {
        ...(config.auto === undefined ? {} : { auto: config.auto }), ...(config.buffer === undefined ? {} : { buffer: config.buffer }),
        ...(config.keep === undefined ? {} : { keep: { tokens: config.keep } }),
    } } }]) };
    const program = Effect.scoped(Effect.gen(function* () {
        const service = yield* Compaction;
        yield* CompactionConfig.effect({ event: { subscribe: () => Stream.empty } }).pipe(Effect.provideService(Config, configService));
        return yield* service.compact({ reason, context, ...(reason === "manual" ? { inputID: "compact" } : {}) });
    })).pipe(Effect.provide(compactionLayer.pipe(Layer.provide(services))));
    let outcome;
    try { outcome = await Effect.runPromise(program, { signal }); }
    catch (error) { signal.throwIfAborted(); throw error; }
    signal.throwIfAborted();
    if (outcome.status === "failed") {
        const error = new Error(`OpenCode compaction ${outcome.error.type}: ${outcome.error.message}`);
        if (callbackFailureData) error.data = callbackFailureData;
        throw error;
    }
    return { outcome, completed, triggerTokens };
}

export function createCompactionExport(binding, { jsonLineInput = false } = {}) {
    const manifest = fixedManifest(binding, { slot: "hook", module_id: "opencode_compact" }, "ordered_many");
    const config = validateConfig(binding.module_config);
    manifest.config_schema = configSchema;
    return {
        manifest,
        async invoke(method, params, invocation) {
            if (method !== "hook.invoke") throw new Error(`Unsupported compaction hook method ${method}`);
            const event = params.event;
            if (event.event !== "before_context" || !event.input.request) return { result: { action: "continue" } };
            invocation.signal.throwIfAborted();
            const input = { ...event.input, messages: event.output.messages,
                token_estimate: event.output.changed ? event.output.token_estimate : event.input.token_estimate };
            // The stock broker's detached history may yield to receive Stop.
            // Keep the direct callback API's existing projection timing.
            const context = await nativeContext(input, input.messages, config, undefined,
                jsonLineInput ? invocation.signal : undefined);
            const reason = input.reason === "manual" ? "manual" : ["overflow", "context_window_exceeded"].includes(input.reason) ? "overflow" : "auto";
            // On this detached, unmeasured path the pinned native due check
            // already runs the estimator before any model request. The hook
            // only needs the components if it actually returns a checkpoint.
            const nativeEstimates = jsonLineInput && input.token_estimate == null && reason === "auto"
                && config.auto !== false && !context.messages.some(message => message.type === "compaction" || message.tokens !== undefined);
            const before = nativeEstimates ? undefined : estimatePrompt(context);
            const { outcome, completed, triggerTokens } = await runNativeCompaction(context, input.request, config, invocation, reason);
            if (outcome.status === "skipped") return { result: { action: "continue" } };
            if (!completed || !completed.text.trim()) throw new Error("Native provider compaction requires a provider-context operation; no local summary was substituted");
            const promptEstimate = before ?? estimatePrompt(context);
            const native = { type: "compaction", status: "completed", summary: completed.text, recent: completed.recent };
            const serialized = toLLMMessages([{ ...native, id: "checkpoint" }], context.model.ref)[0].content[0].text;
            const checkpoint = canonical("User", { Text: { text: serialized } }, "compactor");
            checkpoint.metadata = { opencode_compaction: native, ...checkpointInstructions(input.messages) };
            const currentUser = input.messages.findLast(message => message.role === "User");
            return { result: { action: "context_preparation", output: { ...event.output, messages: [checkpoint], changed: true,
                summary: completed.text, user_message_replacements: currentUser ? [{ source_message_id: currentUser.id, replacement_message_id: checkpoint.id }] : [],
                original_token_estimate: promptEstimate.measured + promptEstimate.estimated, token_estimate: null,
                trigger_tokens: reason === "auto" ? triggerTokens ?? null : null,
                summary_source: "model", skipped_reason: null,
                metadata: { upstream: "@opencode/core@2.0.22/session/compaction", native_service: true,
                    prompt_estimate: promptEstimate, provider_compaction: false } } } };
        } };
}

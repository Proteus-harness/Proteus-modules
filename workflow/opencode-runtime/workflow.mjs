import { contextId } from "./projection-id.mjs";
import { initialProgress, checkpointInput, failedRun } from "../../components/module-runtime-js/workflow-history.mjs";
import { Effect, Stream } from "effect";
import { nativeModelRef, stepSessionId } from "./native-identity.mjs";
import { LLMClient } from "@opencode/ai";
import { make as makeStep } from "@opencode/core/session/runner/step";
import { Service as Bus } from "@opencode/core/bus";
import { Service as Snapshot } from "@opencode/core/snapshot";
import { stepFinish } from "../../components/model-runtime-js/opencode/finish.mjs";
import { Service as ToolOutput } from "@opencode/core/tool-output";
import { Error as ToolError } from "@opencode/core/tool";
import { estimateContext } from "@opencode/core/session/compaction";
import { fixedManifest } from "./manifest.mjs";
import { toolBarrier } from "./dispatch.mjs";
import { selectNativeTools } from "./selection.mjs";
import { repairBrokerCalls, repairNativeCall } from "./repair.mjs";
import { nativeContext } from "./context-projection.mjs";
import { appendModelReply, appendToolResult, beforeModelTools, preparedHistory, reserveToolResult, requestContextPart } from "../../components/module-runtime-js/canonical.mjs";
import { receiveModelResponse, samplingInput } from "../../components/module-runtime-js/model-stream.mjs";
import { createRetryDelay } from "./retry.mjs";
import * as workflowEvents from "../../components/module-runtime-js/workflow-events.mjs";

function samplingContext(messages, chunks, preview = false) {
    if (!chunks.length) return;
    // Preview must not preempt native history errors or a replacement user.
    const anchor = messages.findIndex((m) => (!preview || m != null) && m.role === "User");
    if (preview && typeof messages[anchor]?.id !== "string") return;
    if (anchor === -1) throw new Error("OpenCode conversation has no user message");
    // Context is projected only for sampling. Stable identifiers also allow
    // journal replay to compare the complete model request.
    const key = messages[anchor].id + "/opencode-context";
    const msg = {
        ...messages[anchor],
        id: contextId(key),
        metadata: null,
        parts: chunks.map((chunk, i) => requestContextPart(contextId(key + i), { Context: { chunk } })),
    };
    return { anchor, msg };
}

function nativeEvents(reply, fragments) {
    const events = [{ type: "step-start" }];
    const finish = stepFinish[reply.finish_reason];
    if (!finish) throw new Error("Model stopped with " + reply.finish_reason);
    for (const message of reply.messages)
        for (const part of message.parts) {
            const p = part.payload;
            if (p.Text || p.Reasoning || p.ReasoningSummary) {
                const kind = p.Text ? "text" : "reasoning";
                const id = part.part_id;
                let delta;
                events.push(
                    { type: kind + "-start", id },
                    delta = { type: kind + "-delta", id, text: (p.Text ?? p.Reasoning ?? p.ReasoningSummary).text },
                    { type: kind + "-end", id },
                );
                if (fragments && kind === "text") fragments.push(delta.text);
            }
        }
    for (const { id, name, args } of reply.tool_calls)
        events.push({ type: "tool-call", id, name, input: args, providerExecuted: false });
    const u = reply.usage;
    const usage = u && {
        nonCachedInputTokens:
            u.input_tokens - (u.cached_input_tokens ?? 0) - (u.cache_creation_input_tokens ?? 0),
        cacheReadInputTokens: u.cached_input_tokens,
        cacheWriteInputTokens: u.cache_creation_input_tokens,
        visibleOutputTokens: u.output_tokens - (u.reasoning_output_tokens ?? 0),
        reasoningTokens: u.reasoning_output_tokens,
    };
    events.push(
        {
            type: "step-finish",
            reason: { normalized: finish, raw: reply.finish_reason },
            usage,
        },
        { type: "finish" },
    );
    return events;
}

function replyText(reply) {
    const fragments = [];
    for (const message of reply.messages)
        for (const part of message.parts)
            if (part.payload.Text) fragments.push(part.payload.Text.text);
    return fragments.join("\n");
}

const JSON_BROKER = Symbol();
const BATCH_REPAIR_MIN_CALLS = 8;

export async function workflow({ task, history, runtime }, { hostCall, signal }, ownership = undefined) {
    const jsonBroker = ownership === JSON_BROKER;
    let borrowed = jsonBroker && Array.isArray(history);
    let messages = borrowed ? history : [...history];
    let progress = initialProgress(runtime);
    async function checkpoint(bindings, target, history = progress) {
        const ack = await hostCall("host.history.checkpoint", checkpointInput(history, bindings, target));
        if (ack.revision != null) {
            progress = ack.history;
            messages = ack.messages;
            borrowed = false;
        }
        return ack;
    }
    async function prepare(input, durable = false) {
        signal.throwIfAborted();
        const prepared = await hostCall("host.context.prepare", { input });
        signal.throwIfAborted();
        const p = prepared.output;
        if (!p.changed) return false;
        const candidate = preparedHistory(progress, messages, p, input.reason);
        const ack = await checkpoint([], prepared.target, candidate);
        if (ack.revision == null) {
            if (durable) throw new Error("OpenCode overflow compaction requires a durable checkpoint acknowledgement");
            progress = candidate;
            messages = p.messages;
            borrowed = false;
        }
        signal.throwIfAborted();
        return true;
    }
    try {
        if (runtime.intent) throw new Error("Unsupported OpenCode workflow intent " + runtime.intent);
        const context = await workflowEvents.buildContext(hostCall, task);
        const ref = runtime.model_ref;
        let text = "";
        let measured = runtime.model_context?.at(-1);
        let lastUsage = measured?.kind === "usage" ? measured.last_tokens : null;
        // Pinned SessionRunner.runStep permits one overflow compaction before
        // a completed model step; a later accepted step starts a new allowance.
        let recoverOverflow = true;
        for (;;) {
            signal.throwIfAborted();
            const { output: selection } = await hostCall("host.tools.select", beforeModelTools(task, "opencode"));
            selection.tools = await selectNativeTools(ref, selection.tools, signal);
            const input = samplingInput(runtime, messages, selection.tools, {
                model: ref,
                instructions: runtime.instructions,
                toolCount: selection.tools.length,
                limits: { max_input_tokens: runtime.max_input_tokens, max_output_tokens: null },
                reason: "opencode_before_sampling",
            });
            const { request } = input;
            // Only the JSON broker has detached, typed context. Direct callbacks
            // may mutate it or expose getters; keep their projection after prepare.
            let contextRow;
            if (jsonBroker && Array.isArray(context.chunks) && context.chunks.every(c => typeof c?.content === "string"))
                contextRow = samplingContext(messages, context.chunks, true);
            const estimate = estimateContext(await nativeContext(input, messages, {}, contextRow, jsonBroker ? signal : undefined));
            input.token_estimate = lastUsage == null ? estimate : Math.max(estimate, lastUsage);
            const changed = await prepare(input);
            // Never put the sampling-only row in prepare/checkpoint history.
            if (changed || !contextRow) contextRow = samplingContext(messages, context.chunks);
            request.messages = contextRow ? messages.toSpliced(contextRow.anchor, 0, contextRow.msg) : messages;
            let reply;
            try {
                reply = await receiveModelResponse(
                    request,
                    { hostCall, signal },
                    await createRetryDelay(runtime, signal),
                );
            } catch (error) {
                if (error.modelFailure?.kind !== "context_window_exceeded" || !recoverOverflow) throw error;
                recoverOverflow = false;
                // Failed sampling has produced no admissible tools or assistant
                // items. Compact the committed history through its selected hook,
                // then retry only after Core has accepted that exact replacement.
                const changed = await prepare({ ...input, messages,
                    request: { ...request, messages }, reason: "context_window_exceeded" }, true);
                if (!changed) throw error;
                lastUsage = null;
                continue;
            }
            // The model reply no longer needs the sampling-only context vector.
            request.messages = messages;
            recoverOverflow = true;
            await workflowEvents.modelResponseReceived(hostCall, reply.finish_reason);
            // The JSON broker's callback response is independent of the host's
            // later checkpoint ACK. Collect its text while projecting the events.
            const fragments = jsonBroker ? [] : undefined;
            const events = nativeEvents(reply, fragments);
            const bindings = new Map(jsonBroker && reply.tool_calls.length >= BATCH_REPAIR_MIN_CALLS
                ? (await repairBrokerCalls(reply.tool_calls, selection.tools, signal)).map(call => [
                    call.id, reserveToolResult(call.id, call),
                ])
                : await Promise.all(reply.tool_calls.map(async (call) => [
                    call.id,
                    reserveToolResult(call.id, await repairNativeCall(call, selection.tools, signal)),
                ])));
            // Keep the borrowed broker input until the checkpoint either replaces
            // it or leaves us responsible for appending the local reply.
            messages = appendModelReply(messages, progress, reply, borrowed);
            await checkpoint([...bindings.values()]);
            if (borrowed) {
                messages = [...messages, ...reply.messages];
                borrowed = false;
            }
            // In-process callers can mutate the reply during the checkpoint.
            text = fragments ? fragments.join("\n") : replyText(reply);
            lastUsage = reply.usage ? reply.usage.input_tokens + reply.usage.output_tokens : null;
            const results = new Map();
            const dispatch = toolBarrier(selection.tools, signal);
            const executeTool = ({ call }) =>
                Effect.tryPromise({
                    try: async () => {
                        const binding = bindings.get(call.id);
                        const result = await dispatch(binding.execution_call, () => hostCall("host.tools.execute", {
                            task,
                            call: binding.execution_call,
                        }));
                        results.set(call.id, result);
                        if (!result.ok) throw new ToolError({ message: result.error ?? result.output });
                        return {
                            content: [{ type: "text", text: result.output }],
                            metadata: result.metadata ?? undefined,
                        };
                    },
                    catch: (e) => e,
                });
            const step = await Effect.runPromise(
                makeStep.pipe(
                    Effect.provideService(Bus, { publish: () => Effect.void }),
                    Effect.provideService(Snapshot, { capture: () => Effect.succeed(undefined) }),
                    Effect.provideService(ToolOutput, { truncate: (r) => Effect.succeed(r) }),
                    Effect.provideService(LLMClient.Service, { stream: () => Stream.fromIterable(events) }),
                ),
                { signal },
            );
            const outcome = await Effect.runPromise(
                step.attempt({
                    sessionID: stepSessionId(runtime),
                    assistantMessageID: reply.messages[0]?.id,
                    agent: "build",
                    model: {
                        ref: nativeModelRef(ref),
                        model: { provider: ref.provider, route: {} },
                        cost: [],
                    },
                    isLocationClosed: () => signal.aborted,
                    prepared: {
                        request: { toolChoice: { type: selection.tools.length ? "auto" : "none" } },
                        options: {},
                        executeTool,
                    },
                    recoverContinuation: false,
                    recoverOverflow: Effect.succeed(false),
                    retry: () => Effect.succeed({ retry: false }),
                }),
                { signal },
            );
            // Native execution fibers may settle in a different order. Preserve
            // model call order and the pre-authorized Core result identities.
            for (const [id, binding] of bindings) {
                if (!results.has(id)) throw new Error("OpenCode step ended without a tool result for " + id);
                appendToolResult(messages, progress, binding, results.get(id));
            }
            if (bindings.size) await checkpoint();
            if (outcome._tag !== "Completed")
                throw new Error("Unhandled OpenCode step outcome " + outcome._tag);
            if (!outcome.needsContinuation) break;
        }
        const output = { text, metadata: { workflow: "opencode_loop" } };
        await workflowEvents.turnFinished(hostCall, output);
        return { status: "success", result: { output, ...progress } };
    } catch (error) {
        return failedRun(error, progress);
    }
}

// Only the installed component broker decodes both inputs and callback replies.
export const createBrokerWorkflowExport = binding => {
    const invalid = "Invalid OpenCode workflow binding";
    const manifest = fixedManifest(binding, { module_id: "opencode_loop", slot: "workflow" }, "select_one", invalid);
    if (Object.keys(binding.module_config).length) throw new Error(invalid);
    return {
        manifest,
        invoke(method, params, invocation) {
            if (method !== "run") throw new Error("Unsupported workflow method " + method);
            return workflow(params, invocation, JSON_BROKER);
        },
    };
};

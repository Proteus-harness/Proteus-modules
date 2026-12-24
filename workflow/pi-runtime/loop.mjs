import { setImmediate as yieldIO } from "node:timers/promises";
import { initialProgress, checkpointInput, failedRun } from "../../components/module-runtime-js/workflow-history.mjs";
import { runAgentLoop } from "../../tool/pi-tools/node_modules/@earendil-works/pi-agent-core/dist/agent-loop.js";
import { buildSystemPrompt } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/system-prompt.js";
import { createToolDefinition } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/tools/index.js";
import { SETTINGS_DEFAULTS } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/settings-defaults.js";
import { retryDelayMs } from "../../tool/pi-tools/node_modules/@earendil-works/pi-ai/dist/utils/retry.js";
import { convertToLlm } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/messages.js";
import { estimateContextTokens } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/compaction/compaction.js";
import { resolveModel } from "./model-catalog.mjs";
import { usage as piUsage } from "../../components/pi-runtime-js/assistant-header.mjs";
import { piPromptMarker } from "../../components/pi-runtime-js/prompt-chunk.mjs";
import { executionCall } from "./tool-arguments.mjs";
import { toolLookup } from "../../components/module-runtime-js/tool-lookup.mjs";
import * as workflowEvents from "../../components/module-runtime-js/workflow-events.mjs";
import { appendModelReply, appendToolResult, beforeModelTools, preparedHistory, reserveToolResult, nativeSystemInstruction } from "../../components/module-runtime-js/canonical.mjs";
import { assistant, finishedStream, piHistoryProjector, piMessages } from "../../components/pi-runtime-js/messages.mjs";
import { piResultFields } from "../../components/pi-runtime-js/tool-result.mjs";
import { codingPackage, codingToolNames } from "../../components/pi-runtime-js/coding-profile.mjs";

import { receiveModelResponse, samplingInput } from "../../components/module-runtime-js/model-stream.mjs";

function convertWorkflowMessages(messages) {
    if (!Array.isArray(messages) || Object.getPrototypeOf(messages) !== Array.prototype)
        return convertToLlm(messages);
    // The SDK owns this transcript and our stream reads Core's history instead.
    // Legacy native headers can still require Pi's full role conversion.
    for (const message of messages) {
        const role = message?.role;
        if (role !== "system" && role !== "user" && role !== "assistant" && role !== "toolResult")
            return convertToLlm(messages);
    }
    return messages;
}

function piRetryDelay(failure, attempt) {
    const policy = SETTINGS_DEFAULTS.retry;
    if (!policy.enabled || attempt > policy.maxRetries) return undefined;
    const advice = failure.kind?.retryable?.retry_delay_ms ?? 0;
    return Math.min(policy.maxAgentDelayMs, Math.max(retryDelayMs(policy, attempt), advice));
}

async function initialLoopHistory(history, model, prompt, signal) {
    signal.throwIfAborted();
    const project = piHistoryProjector(model);
    const length = history.length;
    // The SDK history starts with the system prompt and takes a separate
    // prompt tail. The estimator needs neither rewrite. Fill both views while
    // projecting instead of copying and shifting the completed SDK array.
    let first = new Array(length);
    const initial = new Array(Math.max(1, length));
    initial[0] = { role: "system", content: prompt, timestamp: 0 };
    const tail = [];
    for (let index = 0; index < length; index++) {
        // An abort might be sitting on the component's stdin. Let it arrive
        // before the initial projection consumes the rest of a long session.
        if (index !== 0 && index % 1024 === 0) {
            await yieldIO();
            signal.throwIfAborted();
        }
        const row = project(history[index]);
        first[index] = row;
        if (index + 1 < length) initial[index + 1] = row;
        else tail.push(row);
    }

    function estimateHistoryTokens(messages, usageAnchor) {
        // Do not reuse the initial projection if the history changed before sampling.
        if (first && first.length !== messages.length) first = undefined;
        const projected = first ?? piMessages(messages, model);
        const anchor = usageAnchor ? messages.findIndex((m) => m.id === usageAnchor.id) : -1;
        if (anchor >= 0 && projected[anchor]?.role === "assistant") {
            const row = projected[anchor];
            const counters = row.usage;
            // Legacy saved headers may have no counters. Core's usage is
            // estimator-only; preserve the actual journal row either way.
            const usage = counters && typeof counters === "object"
                ? (Array.isArray(counters) ? counters.slice() : { ...counters })
                : piUsage();
            usage.totalTokens = usageAnchor.tokens;
            projected[anchor] = { ...row, usage };
        }
        first = undefined;
        return estimateContextTokens(projected).tokens;
    }

    return { initial, tail, estimateHistoryTokens };
}

export async function workflow({ task, runtime, history }, { hostCall, signal, catalogProvider }) {
    let progress = initialProgress(runtime);
    // The imported canonical history is read-only until we append the first answer.
    let messages = history;
    let borrowed = true;
    const pending = new Map();
    const results = new Map();
    async function checkpoint(bindings, target) {
        const ack = await hostCall("host.history.checkpoint", checkpointInput(progress, bindings, target));
        if (ack.revision !== null) {
            progress = ack.history;
            borrowed &&= ack.messages === messages;
            messages = ack.messages;
        }
    }
    try {
        if (runtime.intent) throw new Error("Unsupported Pi workflow intent " + runtime.intent);
        const model = resolveModel(runtime.model_ref, catalogProvider);
        const context = await workflowEvents.buildContext(hostCall, task);
        const { output: selection } = await hostCall("host.tools.select", beforeModelTools(task, "pi"));
        const specs = selection.tools.toSorted((a, b) => codingToolNames.indexOf(a.name) - codingToolNames.indexOf(b.name));
        let systemChunk;
        const appendParts = [];
        const contextFiles = [];
        context.chunks.forEach(c => {
            const marker = piPromptMarker(c);
            if (marker === "system") systemChunk ??= c;
            else if (marker === "append") appendParts.push(c.content);
            else if (!marker) contextFiles.push({ path: c.path, content: c.content });
        });
        const prompt = buildSystemPrompt({
            cwd: task.cwd,
            customPrompt: systemChunk?.content,
            appendSystemPrompt: appendParts.join("\n\n"),
            selectedTools: specs.map((t) => t.name),
            toolSnippets: Object.fromEntries(specs.map((t) => [t.name, t.metadata?.["pi/prompt_snippet"]])),
            toolGuidelines: Object.fromEntries(
                specs.map((t) => [t.name, t.metadata?.["pi/prompt_guidelines"] ?? []]),
            ),
            contextFiles,
            skills: [],
        });
        const definitionCwd = task.cwd;
        // Of Pi 1.5.2's four coding tools, only edit has an argument preparer.
        let prepareEdit;
        const tools = specs.map((spec) => ({
            name: spec.name,
            label: spec.name,
            description: spec.description,
            parameters: spec.input_schema,
            executionMode: spec.metadata?.["pi/execution_mode"] ?? undefined,
            prepareArguments:
                spec.metadata?.["pi/package"] === codingPackage && spec.name === "edit"
                    ? (prepareEdit ??= createToolDefinition("edit", definitionCwd).prepareArguments)
                    : undefined,
            execute: async (id, args) => {
                const binding = pending.get(id);
                if (!binding) throw new Error("Unbound Pi invocation " + id);
                const result = await hostCall("host.tools.execute", { task, call: { ...binding.execution_call, args } });
                results.set(id, result);
                if (!result.ok) throw new Error(result.error ?? result.output);
                return piResultFields(result, "live");
            },
        }));
        const resolveTool = toolLookup(tools);
        const previousUsage = runtime.model_context?.at(-1);
        let usageAnchor =
            previousUsage?.kind === "usage"
                ? {
                      id: history.findLast((m) => m.role === "Assistant")?.id,
                      tokens: previousUsage.last_tokens,
                  }
                : null;
        const { initial: piHistory, tail, estimateHistoryTokens } = await initialLoopHistory(messages, model, prompt, signal);
        const streamFn = async () => {
            signal.throwIfAborted();
            const input = samplingInput(runtime, messages, specs, {
                model: runtime.model_ref,
                instructions: [...runtime.instructions, nativeSystemInstruction(prompt)],
                toolCount: tools.length,
                limits: { max_input_tokens: model.contextWindow, max_output_tokens: model.maxTokens },
                reason: "pi_before_sampling",
            });
            const { request } = input;
            input.token_estimate = estimateHistoryTokens(messages, usageAnchor);
            const prepared = await hostCall("host.context.prepare", { input });
            const p = prepared.output;
            if (p.changed) {
                progress = preparedHistory(progress, messages, p, "pi_before_sampling");
                borrowed &&= p.messages === messages;
                messages = p.messages;
                await checkpoint([], prepared.target);
            }
            request.messages = messages;
            const reply = await receiveModelResponse(request, { hostCall, signal }, piRetryDelay);
            await workflowEvents.modelResponseReceived(hostCall, reply.finish_reason);
            const answer = assistant(reply, model);
            if (answer.stopReason === "error")
                throw new Error("Pi model stopped with " + reply.finish_reason);
            usageAnchor = { id: reply.messages.at(-1)?.id, tokens: answer.usage.totalTokens };
            // A preparation/checkpoint that replaced history already detached it.
            if (borrowed) {
                messages = messages.slice();
                borrowed = false;
            }
            messages = appendModelReply(messages, progress, reply);
            for (const call of reply.tool_calls)
                pending.set(call.id, reserveToolResult(
                    call.id,
                    executionCall(call, resolveTool(call.name)),
                ));
            await checkpoint([...pending.values()]);
            return finishedStream(answer);
        };
        const trace = async (event) => {
            if (event.type !== "message_end" || event.message.role !== "toolResult") return;
            const msg = event.message;
            // Pi announces the initial prompt too. That row is already in
            // canonical history; only results emitted by this run are new.
            if (msg === tail[0]) return;
            const binding = pending.get(msg.toolCallId);
            const result = results.get(msg.toolCallId) ?? {
                call_id: msg.toolCallId,
                ok: !msg.isError,
                output: "",
                error: msg.content.map((c) => c.text).join("\n"),
                content: [],
                metadata: null,
            };
            appendToolResult(messages, progress, binding, result);
            pending.delete(msg.toolCallId);
            results.delete(msg.toolCallId);
        };
        const answer = (await runAgentLoop(
            tail,
            {
                messages: piHistory,
                tools,
            },
            {
                model,
                reasoning: runtime.reasoning.effort,
                convertToLlm: convertWorkflowMessages,
                finishTurn: async () => {
                    await checkpoint();
                },
            },
            trace,
            signal,
            streamFn,
        )).findLast(message => message.role === "assistant");
        const fragments = [];
        for (const part of answer?.content ?? [])
            if (part.type === "text") fragments.push(part.text);
        const finalText = fragments.join("\n");
        const output = { text: finalText, metadata: { workflow: "pi_loop" } };
        await workflowEvents.turnFinished(hostCall, output);
        return { status: "success", result: { output, ...progress } };
    } catch (error) {
        return failedRun(error, progress);
    }
}

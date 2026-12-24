import { setImmediate as yieldIO } from "node:timers/promises";
import { canonical, NATIVE_SYSTEM_PRIORITY } from "../../components/module-runtime-js/canonical.mjs";
import { getCurrentSystemMessage } from "../../tool/pi-tools/node_modules/@earendil-works/pi-ai/dist/index.js";
import { COMPACTION_SUMMARY_PREFIX, COMPACTION_SUMMARY_SUFFIX } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/messages.js";
import { piHistoryProjector, piMessages, assistant, finishedStream } from "../../components/pi-runtime-js/messages.mjs";
import {
    prepareCompaction,
    compact,
    shouldCompact,
    estimateContextTokens,
    estimateTokens,
    DEFAULT_COMPACTION_SETTINGS,
} from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/compaction/compaction.js";
import { resolveModel } from "./model-catalog.mjs";

const projectionBatch = 1024;

// The broker owns dense JSON rows. Yield only between bounded CPU batches;
// the direct callback API and small histories keep their existing timing.
async function visitBrokerHistory(messages, signal, visit) {
    for (let from = 0; from < messages.length; from += projectionBatch) {
        if (from !== 0) {
            await yieldIO();
            signal.throwIfAborted();
        }
        const to = Math.min(from + projectionBatch, messages.length);
        for (let i = from; i < to; i++) visit(messages[i], i);
    }
}

export function preparation(params, invocation) {
    return prepare(params, invocation, false);
}

export function preparationFromJsonLine(params, invocation) {
    return prepare(params, invocation, true);
}

async function prepare(params, { hostCall, signal, catalogProvider }, jsonLineInputs) {
    const { event } = params;
    const unchanged = { result: { action: "continue" } };
    if (event.event !== "before_context" || !event.input.request) return unchanged;
    const request = event.input.request;
    const model = resolveModel(request.model, catalogProvider);
    const messages = event.output.messages;
    if (jsonLineInputs) signal?.throwIfAborted();
    const interruptProjection = jsonLineInputs && signal && Array.isArray(messages)
        && messages.length > projectionBatch;
    // The estimate is owned by the message set it measures. An earlier hook may
    // have replaced that set without supplying a new estimate.
    const changed = event.output.changed === true;
    const estimate = changed ? event.output.token_estimate : event.input.token_estimate;
    // Only the worker's parsed JSON-line requests can take this path. The
    // pinned Pi predicate uses scalar settings and does not inspect the rows.
    const decision = jsonLineInputs && event.input.reason === "pi_before_sampling"
        && event.output.changed === false && Array.isArray(messages)
        && Number.isInteger(estimate) && estimate >= 0 && estimate <= 0xffff_ffff
        && Number.isFinite(model.contextWindow)
        ? shouldCompact(estimate, model.contextWindow, DEFAULT_COMPACTION_SETTINGS)
        : undefined;
    if (decision === false) {
        // A single user text part takes the first branch of piMessage and
        // cannot affect later tool names. No projected row is read here.
        let project;
        const validate = message => {
            const parts = message?.parts;
            if (message?.role === "User" && Array.isArray(parts) && parts.length === 1
                && typeof parts[0]?.payload?.Text?.text === "string") return;
            (project ??= piHistoryProjector(model))(message);
        };
        if (interruptProjection) await visitBrokerHistory(messages, signal, validate);
        else messages.forEach(validate);
        return unchanged;
    }
    let pi;
    if (interruptProjection) {
        const project = piHistoryProjector(model);
        pi = new Array(messages.length);
        await visitBrokerHistory(messages, signal, (message, i) => { pi[i] = project(message); });
    } else pi = piMessages(messages, model);
    let tokens = estimate;
    if (tokens == null) {
        if (changed) {
            // Usage from a retained assistant describes the earlier prompt.
            // Match Pi's edit/compaction fallback and size only the current rows.
            const system = getCurrentSystemMessage(pi);
            tokens = system ? estimateTokens(system) : 0;
            for (const message of pi)
                if (message.role !== "system") tokens += estimateTokens(message);
        } else tokens = estimateContextTokens(pi).tokens;
    }
    if (!(decision ?? shouldCompact(tokens, model.contextWindow, DEFAULT_COMPACTION_SETTINGS))) return unchanged;
    // Reuse the private projection now that no estimator reads it.
    const entries = pi;
    const storeEntry = (m, i) => {
        const common = {
            id: m.id,
            parentId: i ? messages[i - 1].id : null,
            timestamp: "1970-01-01T00:00:00.000Z",
        };
        const prior = m.metadata?.pi_compaction;
        entries[i] = prior
            ? { ...common, ...prior, type: "compaction" }
            : { ...common, type: "message", message: pi[i] };
    };
    if (interruptProjection) await visitBrokerHistory(messages, signal, storeEntry);
    else messages.forEach(storeEntry);
    const plan = prepareCompaction(entries, DEFAULT_COMPACTION_SETTINGS);
    if (!plan) return unchanged;
    const streamFn = async (_, ctx, options) => {
        signal?.throwIfAborted();
        const instructions = [];
        const history = [];
        for (const m of ctx.messages) {
            const text =
                typeof m.content === "string" ? m.content : (m.content?.map((c) => c.text).join("\n") ?? "");
            if (m.role === "system") instructions.push({ kind: "System", priority: NATIVE_SYSTEM_PRIORITY, text });
            else history.push(canonical("User", { Text: { text } }, "user"));
        }
        const reply = await hostCall("host.model.complete", {
            request: {
                ...request,
                operation: "Complete",
                instructions,
                messages: history,
                tools: [],
                tool_choice: "None",
                cache: { cache_context: false, cache_instructions: false, routing_key: options.sessionId },
                metadata: { suppress_stream_deltas: true },
            },
        });
        // A host callback may resolve while the stopped invocation unwinds.
        // Leave its reply untouched; it must not become a checkpoint summary.
        signal?.throwIfAborted();
        return finishedStream(assistant(reply, model));
    };
    const summary = await compact(
        plan,
        model,
        undefined,
        undefined,
        undefined,
        signal,
        request.reasoning.effort,
        streamFn,
    );
    signal?.throwIfAborted();
    const text = COMPACTION_SUMMARY_PREFIX + summary.summary + COMPACTION_SUMMARY_SUFFIX;
    const compacted = canonical("User", { Text: { text } }, "compactor");
    compacted.metadata = { pi_compaction: summary };
    const cut = messages.findIndex((m) => m.id === summary.firstKeptEntryId);
    if (cut < 0) throw new Error("Pi compaction retained an unknown entry");
    const userIndex = messages.findLastIndex((m) => m.role === "User");
    const currentUser = userIndex === -1 ? undefined : messages[userIndex];
    const replacements =
        currentUser && (userIndex < cut || (cut > 0 && messages.lastIndexOf(currentUser, cut - 1) !== -1))
            ? [{ source_message_id: currentUser.id, replacement_message_id: compacted.id }]
            : [];
    return {
        result: {
            action: "context_preparation",
            output: {
                ...event.output,
                messages: messages.toSpliced(0, cut, compacted),
                changed: true,
                user_message_replacements: replacements,
                summary: summary.summary,
                original_token_estimate: tokens,
                token_estimate: null,
                trigger_tokens: model.contextWindow - DEFAULT_COMPACTION_SETTINGS.reserveTokens,
                summary_source: "model",
                skipped_reason: null,
                metadata: { first_kept_entry_id: summary.firstKeptEntryId },
            },
        },
    };
}

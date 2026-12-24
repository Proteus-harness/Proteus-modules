import { contextText, fileReferenceText, isAssistantDisplayRecord } from "../model-runtime-js/context.mjs";
import { piResultFields } from "./tool-result.mjs";
import { nativeHeader as legacyHeader, piStopReason, usage } from "./assistant-header.mjs";

export { usage };

// Model input binds calls across complete rows, including calls after a result.
// Workflow history instead stops indexing each row at the first result.
export function piModelProjector(model, { omitDisplayOnly = false } = {}) {
    const names = new Map();
    return (message, onLocalUserImage) =>
        piMessage(message, model, names, onLocalUserImage, true, omitDisplayOnly);
}

// Each chronological projection owns only the calls seen so far.
export function piHistoryProjector(model) {
    const names = new Map();
    return message => piMessage(message, model, names);
}

export function piMessages(messages, model) {
    return messages.map(piHistoryProjector(model));
}

// Build default counters only if the native header did not supply usage.
const missingUsage = Symbol();

export function piMessage(message, model, names, onLocalUserImage, indexCompleteRow = false,
    omitDisplayOnly = false) {
    const content = [];
    let displayRecords = 0;
    let hasToolCall = false;
    const native = message.role === "Assistant" ? message.metadata?.pi_native : null;
    for (const [i, { payload }] of message.parts.entries()) {
        const tool = payload.ToolCall;
        if (indexCompleteRow && tool) names.set(tool.call.id, tool.call.name);
        if (payload.Text) content.push({ type: "text", text: payload.Text.text });
        else if (payload.Context) {
            content.push({ type: "text", text: contextText(payload.Context.chunk) });
        } else if (payload.FileRef) {
            const text = fileReferenceText(payload.FileRef);
            if (text === undefined) throw new Error("Unsupported Pi message part: " + Object.keys(payload));
            content.push({ type: "text", text });
        } else if (tool) {
            const { id, name, args } = tool.call;
            if (!indexCompleteRow) names?.set(id, name);
            content.push({ type: "toolCall", id, name, arguments: args });
            hasToolCall = true;
        } else if (payload.ToolResult) {
            const r = payload.ToolResult.result;
            // Pi emits only the first result of this row. Model input still
            // remembers later calls, without projecting or visiting the prefix twice.
            if (indexCompleteRow) {
                for (let j = i + 1; j < message.parts.length; j++) {
                    const later = message.parts[j].payload.ToolCall;
                    if (later) names.set(later.call.id, later.call.name);
                }
            }
            let name = names?.get(r.call_id);
            if (name == null && (!names || indexCompleteRow) && hasToolCall)
                name = content.findLast(block => block.type === "toolCall" && block.id === r.call_id)?.name;
            return {
                role: "toolResult",
                toolName: name ?? message.name,
                toolCallId: r.call_id,
                isError: !r.ok,
                ...piResultFields(r),
                timestamp: 0,
            };
        } else if (payload.Reasoning || payload.ReasoningSummary) {
            content.push({
                type: "thinking",
                thinking: (payload.Reasoning ?? payload.ReasoningSummary).text,
                ...((payload.Reasoning ?? payload.ReasoningSummary).signature
                    ? { thinkingSignature: (payload.Reasoning ?? payload.ReasoningSummary).signature }
                    : {}),
            });
        } else if (isAssistantDisplayRecord(message, payload)) {
            // Canonical display records are not replayed as model content.
            displayRecords++;
            continue;
        } else if (payload.Opaque) {
            // Redacted Pi thinking is provider replay data, not displayable
            // reasoning. Unknown opaque formats stay outside the Pi input.
            const { format, data } = payload.Opaque;
            if (format === "pi/thinking" && data?.type === "thinking"
                && data.redacted === true && typeof data.thinking === "string") {
                const block = structuredClone(data);
                content.push(block);
                hasToolCall ||= block.type === "toolCall";
            }
        } else if (payload.Image?.image) {
            const { image } = payload.Image;
            const block = { type: "image", data: image.data ?? "", mimeType: image.mime_type };
            content.push(block);
            if (message.role === "User" && image.path) onLocalUserImage?.(block, image.path);
        } else throw new Error("Unsupported Pi message part: " + Object.keys(payload));
        if (native && !payload.Opaque) {
            // Historical journals retain full native blocks. Preserve their
            // provider fields, with the canonical content owning the visible data.
            const fields = native.parts?.[i] ?? native.content?.[i];
            if (fields) content[content.length - 1] = { ...fields, ...content.at(-1) };
        }
    }
    if (message.role === "System" || message.role === "Developer")
        return { role: "system", content: content.map((c) => c.text).join("\n"), timestamp: 0 };
    if (message.role === "User") return { role: "user", content, timestamp: 0 };
    if (message.role === "Assistant") {
        // Only model sampling omits the whole row. A truly empty assistant
        // or a row containing other omitted native state retains its position.
        if (omitDisplayOnly && displayRecords !== 0 && displayRecords === message.parts.length) return;
        const counters = message.metadata?.pi_usage;
        const row = {
            role: "assistant",
            provider: model.provider,
            api: model.api,
            model: model.id,
            timestamp: 0,
            usage: counters == null ? missingUsage : usage(counters),
            stopReason: hasToolCall ? "toolUse" : "stop",
            ...(native?.header ?? (native?.content ? legacyHeader(native) : null)),
            content,
        };
        if (row.usage === missingUsage) row.usage = usage();
        return row;
    }
    throw new Error("Unsupported Pi history role: " + message.role);
}

function answerContent(messages, model) {
    const project = piHistoryProjector(model);
    let content;
    for (const message of messages) {
        const projected = project(message).content;
        if (!content?.length) {
            // The projected array is private; adopt it instead of copying its blocks.
            content = Array.isArray(projected) ? projected : [projected];
        } else if (Array.isArray(projected)) {
            for (const part of projected) content.push(part);
        } else content.push(projected);
    }
    return content ?? [];
}

export function assistant(response, model) {
    return {
        role: "assistant",
        content: answerContent(response.messages, model),
        usage: usage(response.usage),
        ...(typeof response.end_turn === "boolean" ? { endTurn: response.end_turn } : {}),
        api: model.api,
        provider: model.provider,
        model: model.id,
        timestamp: 0,
        stopReason: piStopReason[response.finish_reason] ?? "error",
    };
}

export function finishedStream(message) {
    return {
        async *[Symbol.asyncIterator]() {
            yield { type: "done", reason: message.stopReason, message };
        },
        async result() {
            return message;
        },
    };
}

import { randomUUID } from "node:crypto";

// Reserve message identity before the effect; the workflow owns argument repair and dispatch.
export function reserveToolResult(call_id, execution_call) {
    return { call_id, execution_call, message_id: randomUUID(), part_id: randomUUID() };
}

// A broker reply is an array of rows, not a list of JavaScript call arguments.
function appendRows(target, rows) {
    for (let index = 0, count = rows.length; index < count; index++)
        target.push(rows[index]);
}

// A null checkpoint can leave the compacted prefix as the working array.
// Detach only on append. A borrowed input waits for the workflow's ACK.
export function appendModelReply(messages, progress, reply, borrowed = false) {
    if (!borrowed) {
        if (messages === progress.history_replacement) messages = messages.slice();
        appendRows(messages, reply.messages);
    }
    appendRows(progress.new_messages, reply.messages);
    return messages;
}

export function appendToolResult(messages, progress, binding, result) {
    const message = canonical("Tool", { ToolResult: { result } }, "tool", binding);
    messages.push(message);
    progress.new_messages.push(message);
}

// A context projection is request-only; do not turn it into conversation history.
function part(part_id, provenance, scope, payload) {
    return { part_id, provenance, scope, payload };
}

export const conversationPart = (part_id, provenance, payload) =>
    part(part_id, provenance, "conversation", payload);

export const modelPart = (part_id, payload) => conversationPart(part_id, "model", payload);

export const requestContextPart = (part_id, payload) =>
    part(part_id, "context_builder", "request", payload);

// Instructions synthesized from a native system prompt share one canonical rank.
export const NATIVE_SYSTEM_PRIORITY = 100;
export function nativeSystemInstruction(text) {
    return { kind: "System", text, priority: NATIVE_SYSTEM_PRIORITY };
}

const message = (id, role, parts, tool_call_id, metadata) =>
    ({ id, role, phase: null, parts, name: null, tool_call_id, metadata });

export const assistantMessage = (id, parts, metadata) => message(id, "Assistant", parts, null, metadata);

export class ModelParts {
    parts = [];
    native = [];
    calls = [];

    push(id, payload, native) {
        this.parts.push(modelPart(id, payload));
        this.native.push(native);
        if (Object.hasOwn(payload, "ToolCall")) this.calls.push(payload.ToolCall.call);
    }
}

export function canonicalMessage(id, role, parts) {
    return message(id, role, parts, parts[0]?.payload.ToolResult?.result.call_id ?? null, null);
}

export function canonical(role, payload, provenance, binding) {
    return canonicalMessage(binding?.message_id ?? randomUUID(), role,
        [conversationPart(binding?.part_id ?? randomUUID(), provenance, payload)]);
}

export function beforeModelTools(task, phase) {
    return {
        request: {
            task,
            cwd: task.cwd,
            query: null,
            max_tools: null,
            reason: "before_model_request",
            phase,
        },
    };
}

// Construct the replacement only. Each workflow owns its checkpoint and ACK policy.
export function preparedHistory(progress, messages, output, reason) {
    const report = {
        changed: true,
        user_message_replacements: output.user_message_replacements,
        reason,
        input_messages: messages.length,
        output_messages: output.messages.length,
        original_token_estimate: output.original_token_estimate,
        output_token_estimate: output.token_estimate,
        trigger_tokens: output.trigger_tokens,
        summary_source: output.summary_source,
        skipped_reason: output.skipped_reason,
        summary: output.summary,
        metadata: output.metadata,
    };
    return {
        new_messages: [],
        history_replacement: output.messages,
        compactions: [...progress.compactions, report],
    };
}

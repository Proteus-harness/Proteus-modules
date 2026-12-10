import { randomUUID } from "node:crypto";

export function canonicalAnswer(message, id) {
    const calls = [],
        parts = [];
    const nativeParts = [];
    for (const block of message.content) {
        let payload;
        if (block.type === "text") payload = { Text: { text: block.text } };
        else if (block.type === "thinking")
            payload = block.redacted
                ? { Opaque: { format: "pi/thinking", data: structuredClone(block) } }
                : { Reasoning: { text: block.thinking, signature: block.thinkingSignature ?? null } };
        else if (block.type === "toolCall") {
            const call = {
                id: block.id,
                name: block.name,
                args: block.arguments,
                surface: "function",
                raw_arguments: null,
            };
            payload = { ToolCall: { call } };
            calls.push(call);
        } else throw new Error("Unsupported native model content " + block.type);
        // Only retain native fields missing from the canonical block. Long
        // code edits and reasoning text otherwise occur twice in every journal entry.
        if (payload.Opaque) {
            // Its complete native block is already in the opaque payload.
            nativeParts.push({});
        } else {
            const {
                type,
                text,
                thinking,
                thinkingSignature,
                id: callID,
                name,
                arguments: args,
                ...providerFields
            } = block;
            nativeParts.push(providerFields);
        }
        parts.push({ part_id: randomUUID(), provenance: "model", scope: "conversation", payload });
    }
    const { content, ...header } = message;
    const u = message.usage;
    // Preserve native item signatures and source IDs when this conversation resumes.
    const result = {
        id,
        role: "Assistant",
        phase: null,
        parts,
        name: null,
        tool_call_id: null,
        metadata: { pi_native: { header, parts: nativeParts } },
    };
    return {
        messages: [result],
        tool_calls: calls,
        finish_reason: { stop: "Stop", length: "Length", toolUse: "ToolCalls" }[message.stopReason],
        usage: {
            input_tokens: u.input + u.cacheRead + u.cacheWrite,
            output_tokens: u.output,
            cached_input_tokens: u.cacheRead,
            cache_creation_input_tokens: u.cacheWrite,
            reasoning_output_tokens: u.reasoning ?? null,
        },
        end_turn: message.endTurn ?? null,
        provider_metadata: { model: message.model, response_id: message.responseId ?? null },
    };
}

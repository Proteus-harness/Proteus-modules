import { nativeHeader, canonicalFinish, canonicalUsage } from "../../components/pi-runtime-js/assistant-header.mjs";
import { randomUUID } from "node:crypto";
import { assistantMessage, ModelParts } from "../../components/module-runtime-js/canonical.mjs";

import { decodedFunctionCall } from "../../components/model-runtime-js/tool-call.mjs";

export function canonicalAnswer(message, id) {
    const content = new ModelParts();
    for (const block of message.content) {
        let payload;
        if (block.type === "text") payload = { Text: { text: block.text } };
        else if (block.type === "thinking")
            payload = block.redacted
                ? { Opaque: { format: "pi/thinking", data: structuredClone(block) } }
                : { Reasoning: { text: block.thinking, signature: block.thinkingSignature ?? null } };
        else if (block.type === "toolCall") {
            const call = decodedFunctionCall(block.id, block.name, block.arguments);
            payload = { ToolCall: { call } };
        } else throw new Error("Unsupported native model content " + block.type);
        // Only retain native fields missing from the canonical block. Long
        // code edits and reasoning text otherwise occur twice in every journal entry.
        let native;
        if (payload.Opaque) {
            // Its complete native block is already in the opaque payload.
            native = {};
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
            native = providerFields;
        }
        content.push(randomUUID(), payload, native);
    }
    const header = nativeHeader(message);
    const u = message.usage;
    // Preserve native item signatures and source IDs when this conversation resumes.
    return {
        messages: [assistantMessage(id, content.parts, { pi_native: { header, parts: content.native } })],
        tool_calls: content.calls,
        finish_reason: canonicalFinish[message.stopReason],
        usage: canonicalUsage(u),
        end_turn: message.endTurn ?? null,
        provider_metadata: { model: message.model, response_id: message.responseId ?? null },
    };
}

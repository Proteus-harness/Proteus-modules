import { setImmediate as yieldIO } from "node:timers/promises";
import { instructionId } from "./projection-id.mjs";
import { nativeModelRef } from "./native-identity.mjs";
import { toLLMMessages } from "@opencode/core/session/runner/to-llm-message";
import { requestContextPart } from "../../components/module-runtime-js/canonical.mjs";

const KEY = "opencode/synthetic";
const PROJECTED = "opencode/instruction_projection";

function collectInstructionEvents(message, events, durable = false, visitParts) {
    if (!durable && message.metadata?.[PROJECTED]) {
        events.push(message.metadata[PROJECTED]);
        return;
    }
    let originals;
    if (durable) {
        originals = message.metadata?.[KEY];
        // Preserve durable spread semantics, including its malformed-input diagnostic.
        if (originals != null && !Array.isArray(originals)) originals = [...(message.metadata?.[KEY] ?? [])];
    }
    for (const event of (durable ? originals : message.metadata?.[KEY]) ?? []) events.push(event);
    const collectPart = part => {
        const records = part.payload.ToolResult?.result.metadata?.[KEY];
        // Match the one-level flatMap of ToolResult records, including sparse arrays.
        if (Array.isArray(records)) {
            for (let i = 0, length = records.length; i < length; i++)
                if (i in records) events.push(records[i]);
        } else if (records != null) events.push(records);
    };
    if (visitParts) return visitParts(message.parts, collectPart);
    message.parts.forEach(collectPart);
}

// Checkpoints retain original records, never the temporary request projection.
export function checkpointInstructions(messages) {
    const events = [];
    messages.forEach(message => collectInstructionEvents(message, events, true));
    return events.length ? { [KEY]: events } : null;
}

// Canonical metadata is the only persisted instruction state. Native
// SessionInstructions uses these same synthetic records for path deduplication.
export function instructionEvents(messages = []) {
    const events = [];
    messages.forEach(message => collectInstructionEvents(message, events));
    return events;
}

export async function projectInstructions(messages, model, { omitUnchanged = false, signal } = {}) {
    signal?.throwIfAborted();
    const projectionBatch = 1024;
    let budget = projectionBatch;
    // Rebuild the derived projection so a repeated BeforeModel is idempotent.
    let source = omitUnchanged ? undefined : [];
    let prefix = 0;
    const seen = new Set();
    const events = [];
    const eligible = message => !message.metadata?.[PROJECTED];
    // Preserve top-level shape errors before translating any event.
    if (!Array.isArray(messages)) return messages.filter(eligible);
    for (let index = 0, length = messages.length; index < length; index++) {
        if (signal && budget-- === 0) {
            await yieldIO();
            signal.throwIfAborted();
            budget = projectionBatch - 1;
        }
        if (index in messages && messages[index] == null) return messages.filter(eligible);
    }
    async function visitWideParts(parts, collect) {
        for (let part = 0, length = parts.length; part < length; part++) {
            if (budget-- === 0) {
                await yieldIO();
                signal.throwIfAborted();
                budget = projectionBatch - 1;
            }
            if (part in parts) collect(parts[part]);
        }
    }
    function publishEvents(message) {
        for (const [index, event] of events.entries()) {
            const paths = event.metadata?.instruction?.paths ?? [];
            if (paths.every(path => seen.has(path))) continue;
            source ??= messages.slice(0, prefix);
            for (const path of paths) seen.add(path);
            const id = instructionId(`${message.id}:${index}:opencode-instructions`);
            const [native] = toLLMMessages([{ ...event, id }], nativeModelRef(model));
            source.push({
                id, role: "User", phase: null, name: null, tool_call_id: null,
                parts: native.content.map((part, partIndex) => {
                    if (part.type !== "text") throw new Error("Unexpected native synthetic instruction content");
                    return requestContextPart(instructionId(`${id}:${partIndex}`), { Text: { text: part.text } });
                }),
                metadata: { [PROJECTED]: event },
            });
        }
    }
    const append = (message, index) => {
        // Keep the dense unchanged prefix in the original history. Sparse
        // input or the first edit makes the replacement array necessary.
        if (!source && index !== prefix) source = messages.slice(0, prefix);
        if (!eligible(message)) {
            source ??= messages.slice(0, index);
            return;
        }
        if (source) source.push(message);
        else prefix++;
        events.length = 0;
        if (signal && Array.isArray(message.parts) && message.parts.length > projectionBatch) {
            return collectInstructionEvents(message, events, false, visitWideParts).then(() => publishEvents(message));
        }
        collectInstructionEvents(message, events);
        publishEvents(message);
    };
    for (let index = 0, length = messages.length; index < length; index++) {
        // Include sparse slots in the budget: a mostly empty history can
        // still spend a long time scanning without processing a message.
        if (signal && budget-- === 0) {
            await yieldIO();
            signal.throwIfAborted();
            budget = projectionBatch - 1;
        }
        if (index in messages) {
            const pending = append(messages[index], index);
            if (pending) await pending;
        }
    }
    signal?.throwIfAborted();
    // A trailing hole also shortens the replacement supplied by forEach.
    return source ?? (prefix === messages.length ? undefined : messages.slice(0, prefix));
}

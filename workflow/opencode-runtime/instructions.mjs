import { instructionId } from "./projection-id.mjs";
import { nativeModelRef } from "./native-identity.mjs";
import { toLLMMessages } from "@opencode/core/session/runner/to-llm-message";
import { requestContextPart } from "../../components/module-runtime-js/canonical.mjs";

const KEY = "opencode/synthetic";
const PROJECTED = "opencode/instruction_projection";

function collectInstructionEvents(message, events, durable = false) {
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
    message.parts.forEach(part => {
        const records = part.payload.ToolResult?.result.metadata?.[KEY];
        // Match the one-level flatMap of ToolResult records, including sparse arrays.
        if (Array.isArray(records)) {
            for (let i = 0, length = records.length; i < length; i++)
                if (i in records) events.push(records[i]);
        } else if (records != null) events.push(records);
    });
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

export function projectInstructions(messages, model, { omitUnchanged = false } = {}) {
    // Rebuild the derived projection so a repeated BeforeModel is idempotent.
    let source = omitUnchanged ? undefined : [];
    let prefix = 0;
    const seen = new Set();
    const events = [];
    const eligible = message => !message.metadata?.[PROJECTED];
    // Preserve top-level shape errors before translating any event.
    if (!Array.isArray(messages) || messages.some(message => message == null)) {
        return messages.filter(eligible);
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
        collectInstructionEvents(message, events);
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
    };
    messages.forEach(append);
    // A trailing hole also shortens the replacement supplied by forEach.
    return source ?? (prefix === messages.length ? undefined : messages.slice(0, prefix));
}

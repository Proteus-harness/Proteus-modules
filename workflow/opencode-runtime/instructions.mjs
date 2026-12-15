import { instructionId } from "./projection-id.mjs";
import { nativeModelRef } from "./native-identity.mjs";
import { toLLMMessages } from "@opencode/core/session/runner/to-llm-message";
import { requestContextPart } from "../../components/module-runtime-js/canonical.mjs";

const KEY = "opencode/synthetic";
const PROJECTED = "opencode/instruction_projection";

function collectInstructionEvents(message, events) {
    if (message.metadata?.[PROJECTED]) {
        events.push(message.metadata[PROJECTED]);
        return;
    }
    for (const event of message.metadata?.[KEY] ?? []) events.push(event);
    collectToolInstructions(message, events);
}

function collectToolInstructions(message, events) {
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
    messages.forEach(message => {
        const records = message.metadata?.[KEY];
        if (records != null) {
            // Keep the original spread diagnostic for non-array metadata.
            const outer = Array.isArray(records) ? records : [...(message.metadata?.[KEY] ?? [])];
            for (const event of outer) events.push(event);
        }
        collectToolInstructions(message, events);
    });
    return events.length ? { [KEY]: events } : null;
}

// Canonical metadata is the only persisted instruction state. Native
// SessionInstructions uses these same synthetic records for path deduplication.
export function instructionEvents(messages = []) {
    const events = [];
    messages.forEach(message => collectInstructionEvents(message, events));
    return events;
}

export function projectInstructions(messages, model) {
    // Rebuild the derived projection so a repeated BeforeModel is idempotent.
    const source = messages.filter(message => !message.metadata?.[PROJECTED]);
    const seen = new Set();
    let insertions;
    const events = [];
    for (let i = 0; i < source.length; i++) {
        const message = source[i];
        events.length = 0;
        collectInstructionEvents(message, events);
        for (const [index, event] of events.entries()) {
            const paths = event.metadata?.instruction?.paths ?? [];
            if (paths.every(path => seen.has(path))) continue;
            for (const path of paths) seen.add(path);
            const id = instructionId(`${message.id}:${index}:opencode-instructions`);
            const [native] = toLLMMessages([{ ...event, id }], nativeModelRef(model));
            (insertions ??= []).push([i + 1, {
                id, role: "User", phase: null, name: null, tool_call_id: null,
                parts: native.content.map((part, partIndex) => {
                    if (part.type !== "text") throw new Error("Unexpected native synthetic instruction content");
                    return requestContextPart(instructionId(`${id}:${partIndex}`), { Text: { text: part.text } });
                }),
                metadata: { [PROJECTED]: event },
            }]);
        }
    }
    if (!insertions) return source;

    // Expand the fresh filtered array from the tail so each range moves at most once.
    let end = source.length;
    let write = end + insertions.length;
    source.length = write;
    for (let i = insertions.length - 1; i >= 0; i--) {
        const [after, projected] = insertions[i];
        if (after < end) {
            write -= end - after;
            source.copyWithin(write, after, end);
        }
        source[--write] = projected;
        end = after;
    }
    return source;
}

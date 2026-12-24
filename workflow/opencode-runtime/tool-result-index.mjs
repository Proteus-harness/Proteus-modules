import { setImmediate as yieldIO } from "node:timers/promises";

const projectionBatch = 1024;

export async function compactionToolResultIndex(messages, signal) {
    signal?.throwIfAborted();
    const results = new Map();
    let budget = projectionBatch;
    let position = 0;
    {
        // Index the last result between a call and the next occurrence of its
        // id. Consuming the reverse match prevents reuse by an older call.
        const pending = new Map();
        for (let row = messages.length - 1; row >= 0; row--) {
            if (signal && budget-- === 0) {
                await yieldIO();
                signal.throwIfAborted();
                budget = projectionBatch - 1;
            }
            if (!(row in messages)) continue;
            const parts = messages[row].parts;
            for (let part = parts.length - 1; part >= 0; part--, position++) {
                // One unusually large row should yield as readily as many
                // small ones. Count sparse slots, too, without moving offsets.
                if (signal && budget-- === 0) {
                    await yieldIO();
                    signal.throwIfAborted();
                    budget = projectionBatch - 1;
                }
                if (!(part in parts)) continue;
                const { payload } = parts[part];
                if (payload.ToolResult) {
                    const result = payload.ToolResult.result;
                    if (!pending.has(result.call_id)) pending.set(result.call_id, result);
                }
                const call = payload.ToolCall?.call;
                if (call && pending.has(call.id)) {
                    results.set(position, pending.get(call.id));
                    pending.delete(call.id);
                }
            }
        }
    }
    signal?.throwIfAborted();
    return { results, position };
}

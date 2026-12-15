// Shared model/v1 envelopes only. Native payloads and metadata stay provider-owned.
export function modelPart(part_id, payload) {
    return { part_id, provenance: "model", scope: "conversation", payload };
}

export function assistantMessage(id, parts, metadata) {
    return { id, role: "Assistant", phase: null, parts, name: null, tool_call_id: null, metadata };
}

// Canonical ContextChunk projection shared by JavaScript model adapters.
// Core validates render_mode; provider metadata never selects the envelope.
export function contextText(chunk) {
    if (chunk.render_mode === "verbatim") return chunk.content;
    const path = chunk.path == null ? "" : ` (${chunk.path})`;
    return `Context from ${chunk.source}${path}:\n${chunk.content}`;
}

export function fileReferenceText(file) {
    // Existing embedded text is authoritative. A path-only reference is a
    // label, matching the native model-pack fallback, never a file read.
    if (typeof file.content === "string") return file.content;
    if (file.content == null && typeof file.path === "string") return `File reference: ${file.path}\n`;
}

// Canonical observations are retained by the journal, not replayed as tools.
export function isAssistantDisplayRecord(message, payload) {
    if (message.role !== "Assistant") return false;
    // Most assistant parts carry actual model content, not an observation.
    // Only candidates need an allocated key list to confirm their shape.
    if (payload !== null && typeof payload === "object" &&
        !("Citation" in payload) && !("HostedToolActivity" in payload)) return false;
    if (Object.keys(payload).length !== 1) return false;
    const citation = payload.Citation?.citation;
    if (citation !== null && typeof citation === "object") return true;
    const activity = payload.HostedToolActivity?.activity;
    if (typeof activity?.id !== "string" || !activity.id ||
        (activity.status?.state !== "completed" && activity.status?.state !== "failed")) return false;
    if (activity.kind === "web_search") return typeof activity.action?.type === "string";
    if (activity.kind === "file_search") return Array.isArray(activity.queries) && Array.isArray(activity.results);
    return false;
}

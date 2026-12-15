// Source describes provenance; only the metadata marker selects a prompt role.
const promptMarker = "pi/prompt";
const sources = {
    project: "pi:project_context",
    system: "pi:system_prompt",
    append: "pi:append_system_prompt",
};

export function piContextChunk(kind, path, content) {
    return { source: sources[kind], path, content, render_mode: "verbatim", score: null,
        metadata: kind === "project" ? null : { [promptMarker]: kind } };
}

export const piPromptMarker = chunk => chunk.metadata?.[promptMarker];

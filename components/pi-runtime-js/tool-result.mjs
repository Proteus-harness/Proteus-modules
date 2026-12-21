// Pi tool-result metadata travels through the canonical journal unchanged.
const detailsKey = "pi/details";
const structuredKey = "pi/structured_content";

export function piResultMetadata(value) {
    return { [detailsKey]: value.details ?? null, [structuredKey]: value.structuredContent ?? null };
}

export function piResultFields(result, mode) {
    const content = [];
    if (result.ok) {
        if (result.output || result.error) content.push({ type: "text", text: result.output });
    } else {
        // Shell/Git report status separately from captured diagnostics.
        if (result.error) content.push({ type: "text", text: result.error });
        if (result.output && result.output !== result.error)
            content.push({ type: "text", text: result.output });
    }
    for (const item of result.content) {
        if (item.type === "text") content.push({ type: "text", text: item.text });
        else if (item.type === "json" && item.value !== undefined)
            content.push({ type: "text", text: JSON.stringify(item.value) });
        else if (item.type === "image")
            content.push({ type: "image", data: item.data, mimeType: item.mime_type });
        // Pi's ToolResultMessage has no binary block. Keep canonical bytes in
        // the result; only the provider-facing projection needs a placeholder.
        else if (item.type === "binary")
            content.push({ type: "text", text: "[Binary attachment omitted from Pi model context: only text and images are supported.]" });
        else throw new Error("Unsupported tool content: " + item.type);
    }
    const fields = { content, details: result.metadata?.[detailsKey] };
    // A history row has no live SDK structured result.
    if (mode === "live") fields.structuredContent = result.metadata?.[structuredKey] ?? undefined;
    return fields;
}

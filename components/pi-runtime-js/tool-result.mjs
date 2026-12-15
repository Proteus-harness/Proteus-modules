// Pi tool-result metadata travels through the canonical journal unchanged.
const detailsKey = "pi/details";
const structuredKey = "pi/structured_content";

export function piResultMetadata(value) {
    return { [detailsKey]: value.details ?? null, [structuredKey]: value.structuredContent ?? null };
}

export function piResultFields(result, mode) {
    const content = [];
    if (result.output || result.error)
        content.push({ type: "text", text: result.ok ? result.output : (result.error ?? result.output) });
    for (const item of result.content) {
        if (item.type === "text") content.push({ type: "text", text: item.text });
        else if (item.type === "json" && item.value !== undefined)
            content.push({ type: "text", text: JSON.stringify(item.value) });
        else if (item.type === "image")
            content.push({ type: "image", data: item.data, mimeType: item.mime_type });
        else throw new Error("Unsupported tool content: " + item.type);
    }
    const fields = { content, details: result.metadata?.[detailsKey] };
    // A history row has no live SDK structured result.
    if (mode === "live") fields.structuredContent = result.metadata?.[structuredKey] ?? undefined;
    return fields;
}

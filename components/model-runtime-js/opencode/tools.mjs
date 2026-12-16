import { inlineFilePart } from "./inline-attachment.mjs";

// Only the OpenCode wire definition is shared, not tool selection or admission.
export function nativeToolDefinition(tool, tagged = false) {
    const name = tool.name;
    const description = tool.description;
    const inputSchema = tool.input_schema;
    // Compaction's durable definitions have a discriminator, not an output schema.
    if (tagged) return { type: "tool", name, description, inputSchema };
    return {
        name, description, inputSchema,
        ...(tool.surface?.output_schema != null ? { outputSchema: tool.surface.output_schema } : {}),
    };
}

const text = text => ({ type: "text", text });

// Model history validates every entry and renders JSON as text.
export const modelToolContent = (result, unsupported) => {
    const projected = [text(result.output)];
    for (const block of result.content ?? []) {
        if (block.type === "text") projected.push(text(block.text));
        else if (block.type === "json") projected.push(text(JSON.stringify(block.value)));
        else if (block.type === "image") projected.push(inlineFilePart(block));
        else projected.push(unsupported("Unsupported model tool-result content: " + block.type));
    }
    return projected;
};

// Durable compaction skips holes and accepts only text and inline images.
export const compactionToolContent = result => {
    const projected = [text(result.output)];
    (result.content ?? []).forEach(block => {
        if (block.type === "text") projected.push(text(block.text));
        else if (block.type === "image" && typeof block.mime_type === "string" &&
            /^image\//i.test(block.mime_type) && typeof block.data === "string") projected.push(inlineFilePart(block));
        else throw new Error("Unsupported canonical OpenCode tool-result content; only text and inline images are bridged");
    });
    return projected;
};

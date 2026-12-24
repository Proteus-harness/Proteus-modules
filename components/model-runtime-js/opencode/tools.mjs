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
const pdfResult = block => block.type === "binary" && block.mime_type === "application/pdf"
    && typeof block.data === "string" && block.data.length > 0;
const omittedPdf = () => text("[PDF attachment retained in the tool result but omitted from OpenCode model context.]");


// Model history validates every entry and renders JSON as text.
function modelToolBlock(block, unsupported) {
    if (block.type === "text") return text(block.text);
    if (block.type === "json") return text(JSON.stringify(block.value));
    if (block.type === "image") return inlineFilePart(block);
    if (pdfResult(block)) return omittedPdf();
    return unsupported("Unsupported model tool-result content: " + block.type);
}

export const modelToolContent = (result, unsupported) => {
    const projected = [text(result.output)];
    for (const block of result.content ?? []) projected.push(modelToolBlock(block, unsupported));
    return projected;
};

export async function modelToolContentWithCheckpoints(result, unsupported, checkpoint) {
    const projected = [text(result.output)];
    for (const block of result.content ?? []) {
        const paused = checkpoint();
        if (paused) await paused;
        projected.push(modelToolBlock(block, unsupported));
    }
    return projected;
}

// The native history projection skips holes. As on the sampling path, JSON
// is text only in this copy; the canonical tool result still owns the JSON.
export const compactionToolContent = (result, visit) => {
    const projected = [text(result.output)];
    const blocks = result.content ?? [];
    const append = block => {
        if (block.type === "text") projected.push(text(block.text));
        else if (block.type === "json" && Object.hasOwn(block, "value")) {
            const json = JSON.stringify(block.value);
            if (json === undefined) throw new Error("Invalid canonical OpenCode JSON tool-result value");
            projected.push(text(json));
        } else if (block.type === "image" && typeof block.mime_type === "string" &&
            /^image\//i.test(block.mime_type) && typeof block.data === "string") projected.push(inlineFilePart(block));
        else if (pdfResult(block)) projected.push(omittedPdf());
        else throw new Error("Unsupported canonical OpenCode tool-result content; only text, JSON, and inline images are bridged");
    };
    if (visit) return visit(blocks, append).then(() => projected);
    blocks.forEach(append);
    return projected;
};

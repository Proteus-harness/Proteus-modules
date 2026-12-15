import { inlineFilePart } from "./inline-attachment.mjs";

// Only content DTOs: error envelopes, permissions and routing stay with callers.
const text = text => ({ type: "text", text });

function contentBlock(block, strictInlineImages, unsupported) {
    if (block.type === "text") return text(block.text);
    if (!strictInlineImages && block.type === "json") return text(JSON.stringify(block.value));
    if (block.type === "image" && (!strictInlineImages ||
        (typeof block.mime_type === "string" && /^image\//i.test(block.mime_type) && typeof block.data === "string")))
        return inlineFilePart(block);
    if (strictInlineImages)
        throw new Error("Unsupported canonical OpenCode tool-result content; only text and inline images are bridged");
    return unsupported("Unsupported model tool-result content: " + block.type);
}

function content(result, strictInlineImages, unsupported) {
    const projected = [text(result.output)];
    // Preserve the compaction projection's treatment of sparse arrays and the
    // model path's iteration/validation of every entry.
    if (strictInlineImages) (result.content ?? []).forEach(block => { projected.push(contentBlock(block, true)); });
    else for (const block of result.content ?? []) projected.push(contentBlock(block, false, unsupported));
    return projected;
}

export const modelToolContent = (result, unsupported) => content(result, false, unsupported);
export const compactionToolContent = result => content(result, true);

// Pure OpenCode compaction tool-result projection.
import { inlineFileMatch } from "../../components/model-runtime-js/opencode/inline-attachment.mjs";

export function canonicalToolResult(part) {
    const value = part.result.value;
    const failed = part.result.type === "error";
    const envelope = failed && value !== null && typeof value === "object"
        && Object.hasOwn(value, "error") && Array.isArray(value.content);
    const blocks = part.result.type === "content" ? value : envelope ? value.content : null;
    let output;
    let error = null;
    let content = [];
    if (blocks !== null) {
        // Only a leading text block can become output without reordering media.
        const leadingText = blocks[0]?.type === "text";
        output = leadingText ? blocks[0].text : "";
        if (leadingText && Array.isArray(blocks)) {
            const end = blocks.length;
            content = new Array(end - 1);
            for (let i = 1; i < end; i++)
                if (i in blocks) content[i - 1] = canonicalToolResultBlock(blocks[i]);
        } else {
            content = (leadingText ? blocks.slice(1) : blocks).map(canonicalToolResultBlock);
        }
        if (failed) error = typeof value.error?.message === "string" ? value.error.message
            : typeof value.error === "string" ? value.error : JSON.stringify(value.error) ?? output;
    } else {
        const literalText = typeof value === "string";
        output = literalText ? value : JSON.stringify(value);
        // JSON-valued errors use the same rendering for both fields.
        // A literal string retains its raw display text and quoted error.
        error = failed ? (literalText ? JSON.stringify(value) : output) : null;
    }
    return { ToolResult: { result: { call_id: part.id, ok: !failed, output, content, error, metadata: null } } };
}

function canonicalToolResultBlock(item) {
    if (item.type === "text") return { type: "text", text: item.text };
    const match = item.type === "file" && inlineFileMatch(item.uri);
    if (!match || match[1] !== item.mime || !/^image\//i.test(item.mime)) {
        throw new Error("Unsupported native OpenCode tool-result attachment; expected an inline image");
    }
    return { type: "image", mime_type: item.mime, data: match[2] };
}

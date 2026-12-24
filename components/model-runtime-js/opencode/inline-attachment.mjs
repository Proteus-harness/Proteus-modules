// Common wire shape only: callers keep their own type and MIME rules.
export function inlineFilePart(block) {
    return { type: "file", mime: block.mime_type, uri: `data:${block.mime_type};base64,${block.data}` };
}

const legacyPattern = /^data:([^;]+);base64,(.*)$/s;
const marker = ";base64,";

export function inlineFileMatch(uri) {
    // Keep non-string coercion compatible with the former regexp.
    if (typeof uri !== "string") return legacyPattern.exec(uri);
    if (!uri.startsWith("data:")) return null;
    const mimeEnd = uri.indexOf(";", 5);
    if (mimeEnd <= 5 || !uri.startsWith(marker, mimeEnd)) return null;
    // Only the header needs to be inspected. The payload is returned as
    // before, without scanning potentially megabytes of attachment text.
    return Object.assign([uri, uri.slice(5, mimeEnd), uri.slice(mimeEnd + marker.length)], {
        index: 0, input: uri, groups: undefined,
    });
}

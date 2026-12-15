// Common wire shape only: callers keep their own type and MIME rules.
export function inlineFilePart(block) {
    return { type: "file", mime: block.mime_type, uri: `data:${block.mime_type};base64,${block.data}` };
}

export const inlineFileMatch = uri => /^data:([^;]+);base64,(.*)$/s.exec(uri);

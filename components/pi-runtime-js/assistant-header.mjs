// Completed replies only. Errors and cancellation stay on the provider failure path.
export const piStopReason = Object.freeze({ Stop: "stop", Length: "length", ToolCalls: "toolUse" });
export const canonicalFinish = Object.freeze(Object.fromEntries(
    Object.entries(piStopReason).map(([finish, reason]) => [reason, finish]),
));

// Write compact headers and read legacy full messages with the same projection.
// Canonical parts, not the header, own content.
export function nativeHeader({ content: _content, ...header }) {
    return header;
}

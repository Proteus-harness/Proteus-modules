import { canonicalTokenUsage } from "../model-runtime-js/token-usage.mjs";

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

// Pi counts cache separately from input; reasoning is already inside Pi's output.
export function usage(value) {
    const cached = value?.cached_input_tokens ?? 0;
    const written = value?.cache_creation_input_tokens ?? 0;
    return {
        input: (value?.input_tokens ?? 0) - cached - written,
        output: value?.output_tokens ?? 0,
        // Reasoning is part of output, not an extra contribution to totalTokens.
        ...(value?.reasoning_output_tokens != null ? { reasoning: value.reasoning_output_tokens } : {}),
        cacheRead: cached,
        cacheWrite: written,
        totalTokens: (value?.input_tokens ?? 0) + (value?.output_tokens ?? 0),
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
    };
}

export function canonicalUsage(value) {
    return canonicalTokenUsage(value.input + value.cacheRead + value.cacheWrite, value.output,
        value.cacheRead, value.cacheWrite, value.reasoning ?? null);
}

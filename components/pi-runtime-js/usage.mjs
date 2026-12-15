// Pi and model/v1 count cached input on opposite sides of the conversion.
// These five model/v1 fields belong to one Pi wire codec, not to either caller.
const input = "input_tokens";
const output = "output_tokens";
const cacheRead = "cached_input_tokens";
const cacheWrite = "cache_creation_input_tokens";
const reasoning = "reasoning_output_tokens";

export function usage(value) {
    const cached = value?.[cacheRead] ?? 0;
    const written = value?.[cacheWrite] ?? 0;
    return {
        input: (value?.[input] ?? 0) - cached - written,
        output: value?.[output] ?? 0,
        // Reasoning is part of output, not an extra contribution to totalTokens.
        ...(value?.[reasoning] != null ? { reasoning: value[reasoning] } : {}),
        cacheRead: cached,
        cacheWrite: written,
        totalTokens: (value?.[input] ?? 0) + (value?.[output] ?? 0),
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
    };
}

export function canonicalUsage(value) {
    return {
        [input]: value.input + value.cacheRead + value.cacheWrite,
        [output]: value.output,
        [cacheRead]: value.cacheRead,
        [cacheWrite]: value.cacheWrite,
        [reasoning]: value.reasoning ?? null,
    };
}

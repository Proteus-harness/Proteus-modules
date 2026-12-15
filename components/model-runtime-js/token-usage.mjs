// model/v1 keeps cached input and reasoning output inside their respective totals.
export function canonicalTokenUsage(input_tokens, output_tokens, cached_input_tokens, cache_creation_input_tokens, reasoning_output_tokens) {
    return { input_tokens, output_tokens, cached_input_tokens, cache_creation_input_tokens, reasoning_output_tokens };
}

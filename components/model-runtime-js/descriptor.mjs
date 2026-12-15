// Only the chat wire shape is shared. Each adapter supplies its own native limits and flags.
export function chatDescriptor(adapter_id, { tools, parallel, reasoning, image, inputLimit, outputLimit }) {
    return { adapter_id, hosted_tools: [], capabilities: {
        supports_tools: tools, supports_parallel_tool_calls: parallel,
        supports_freeform_tools: false, supports_streaming: true, supports_json_schema: false,
        supports_system_role: true, supports_developer_role: true, supports_cache_hints: true,
        supports_reasoning_config: reasoning, supports_compaction: false,
        supports_image_input: image, supports_file_input: false, provider_hosted_tools: [],
        max_input_tokens: inputLimit, max_output_tokens: outputLimit,
    } };
}

export function modelManifest(module_id, module_features, config_schema) {
    return { slot: "model", module_id, contract_version: "v1", composition: "select_one", module_features, config_schema };
}

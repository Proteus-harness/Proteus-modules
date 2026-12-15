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

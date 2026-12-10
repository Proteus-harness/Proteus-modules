const field = (key, value) => ({ key, title: key, description: `OpenCode 2.0.22 ${key}`, value,
    default: null, required: false, advanced: true, unit: null });
export const configSchema = { fields: [
    field("auto", { type: "boolean" }),
    field("buffer", { type: "integer", minimum: 0, maximum: null }),
    field("keep", { type: "integer", minimum: 0, maximum: null }),
    field("models", { type: "json" }),
] };
// Snapshot the shared key definitions, not later edits to the exported form.
const supportedKeys = new Set(configSchema.fields.map(({ key }) => key));

export function validateConfig(config) {
    if (!config || typeof config !== "object" || Array.isArray(config)) throw new Error("Invalid OpenCode compaction config");
    for (const key of Object.keys(config)) if (!supportedKeys.has(key)) throw new Error(`Unknown OpenCode compaction config ${key}`);
    if (config.auto !== undefined && typeof config.auto !== "boolean") throw new Error("auto must be boolean");
    for (const key of ["buffer", "keep"]) if (config[key] !== undefined && (!Number.isSafeInteger(config[key]) || config[key] < 0)) throw new Error(`${key} must be a nonnegative integer`);
    if (config.models !== undefined) {
        if (!config.models || typeof config.models !== "object" || Array.isArray(config.models)) throw new Error("models must be a map");
        for (const value of Object.values(config.models)) {
            if (!value || typeof value !== "object" || Array.isArray(value)) throw new Error("model limits must be an object");
            for (const key of Object.keys(value)) if (!["context", "input", "output", "native_compaction"].includes(key)) throw new Error(`Unknown model compaction field ${key}`);
            for (const key of ["context", "input", "output"]) if (value[key] !== undefined && (!Number.isSafeInteger(value[key]) || value[key] < 0)) throw new Error(`model ${key} must be a nonnegative integer`);
            if (value.native_compaction !== undefined && typeof value.native_compaction !== "boolean") throw new Error("native_compaction must be boolean");
        }
    }
    return config;
}

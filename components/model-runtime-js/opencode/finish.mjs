// Compaction accepts summaries, a step can also request tools, and a provider can report Error.
export const summaryFinish = Object.freeze({ Stop: "stop", Length: "length", ContentFilter: "content-filter" });
export const stepFinish = Object.freeze({ ...summaryFinish, ToolCalls: "tool-calls", Unknown: "unknown" });

// Keep exact native keys: e.g. ["stop"] is not the string "stop".
const canonical = new Map(Object.entries({ ...stepFinish, Error: "error" }).map(([key, value]) => [value, key]));
export const canonicalFinish = value => canonical.get(value);

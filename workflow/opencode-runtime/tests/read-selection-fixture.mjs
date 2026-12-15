import { Input as NativeReadInput } from "@opencode/core/tool/plugin/read";
import { definition } from "@opencode/core/tool/runtime";

export function readSelection(description, options = {}) {
    const tool = { name: "read", description, input_schema: definition({ name: "read", input: NativeReadInput }).inputSchema, ...options };
    return () => ({ output: { tools: [tool], metadata: null }, candidates: [{ name: tool.name, safety: "ReadOnly" }] });
}

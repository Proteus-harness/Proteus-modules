import { validateToolArguments } from "../../tool/pi-tools/node_modules/@earendil-works/pi-ai/dist/index.js";

// The Core checkpoint binds the executable call before upstream runs it.
// Use the same native preparation/coercion while keeping the sampled call intact.
export function executionCall(call, tool) {
    if (!tool) return call;
    try {
        const input = call.args;
        // Pi's validator clones its input; only the preparer needs our private copy.
        const prepared = tool.prepareArguments ? tool.prepareArguments(structuredClone(input)) : input;
        const args = validateToolArguments(tool, { name: call.name, arguments: prepared });
        return { ...call, args };
    } catch {
        // Upstream runAgentLoop remains responsible for its validation error and
        // tool-result message. It will not execute this invalid binding.
        return call;
    }
}

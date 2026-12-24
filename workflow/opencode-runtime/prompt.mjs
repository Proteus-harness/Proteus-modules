import { fixedManifest } from "./manifest.mjs";
import { projectInstructions } from "./instructions.mjs";
import { nativeSystemInstruction } from "../../components/module-runtime-js/canonical.mjs";
import { nativeSystemPrompt } from "./system-prompt.mjs";

export function createPromptExport(binding) {
    const manifest = fixedManifest(binding, { slot: "hook", module_id: "opencode_prompt" }, "ordered_many");
    if (Object.keys(binding.module_config).some(key => key !== "agent_system")) throw new Error("Unknown OpenCode prompt config field");
    if (binding.module_config.agent_system !== undefined && typeof binding.module_config.agent_system !== "string") throw new Error("agent_system must be a string");
    manifest.config_schema = { fields: [{ key: "agent_system", title: "Agent system", description: "Explicit native agent.system override", value: { type: "string", multiline: true, secret: false }, default: null, required: false, advanced: true, unit: null }] };
    return {
        manifest,
        async invoke(method, input, { signal }) {
            if (method !== "hook.invoke") throw new Error(`Unsupported prompt hook method ${method}`);
            if (input.event.event !== "before_model") return { result: { action: "continue" } };
            const request = input.event.request;
            signal.throwIfAborted();
            const text = await nativeSystemPrompt(request.model, request.tools.map(tool => tool.name), binding.module_config.agent_system);
            signal.throwIfAborted();
            const messages = await projectInstructions(request.messages, request.model, { omitUnchanged: true, signal });
            signal.throwIfAborted();
            const instructions = [...request.instructions, nativeSystemInstruction(text)];
            // Core already owns the same history. Only return the large
            // context frame when this hook inserts or drops projected rows.
            return { result: messages === undefined ? { action: "model_instructions", instructions }
                : { action: "model_context", messages, instructions } };
        },
    };
}

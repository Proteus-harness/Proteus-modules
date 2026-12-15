import { modelExport } from "../../../../model/pi-provider/adapter.mjs";
import { ModelRuntime } from "../../node_modules/@earendil-works/pi-coding-agent/dist/core/model-runtime.js";
import { resolveModel } from "../../../../workflow/pi-runtime/model-catalog.mjs";

export const model = resolveModel({ model: "deepseek-v4.1-flash" }, "opencode-go");
const binding = {
    module_id: "pi_codex",
    contract_version: "v1",
    module_config: { implementation: "opencode-go" },
};

export const requestFor = routingKey => ({
    model: { provider: "pi_codex", model: model.id },
    messages: [], tools: [], instructions: [], tool_choice: "None",
    reasoning: { effort: "high" },
    sampling: { temperature: null, top_p: null },
    limits: { max_output_tokens: null },
    cache: { routing_key: routingKey, cache_context: true },
});

export async function withModelStream(produce, invoke, selectedModel = model) {
    const create = ModelRuntime.create;
    ModelRuntime.create = async () => ({ getModel: () => selectedModel, streamSimple: produce });
    try {
        return await invoke(modelExport(binding));
    } finally {
        ModelRuntime.create = create;
    }
}

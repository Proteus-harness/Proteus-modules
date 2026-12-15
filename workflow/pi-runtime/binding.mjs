import { catalogProviders, defaultCatalog } from "./catalogs.mjs";

const slots = {
    workflow: { id: "pi_loop", version: "v1", method: "run", entry: "workflow", load: () => import("./loop.mjs") },
    hook: { id: "pi_compact", version: "v1", method: "hook.invoke", entry: "preparation", load: () => import("./compaction.mjs") },
    context: { id: "pi_context", version: "v1", method: "build", entry: "context", load: () => import("./context.mjs") },
};

// Bind during initialize, not on first invocation: a missing selected adapter must fail startup.
export async function loadJsonLineExport(binding) {
    const contract = contractFor(binding);
    const selected = await contract.load();
    return handler(binding, contract, binding.slot === "hook" ? selected.preparationFromJsonLine : selected[contract.entry]);
}

export function bind(binding, implementations) {
    const contract = contractFor(binding);
    return handler(binding, contract, implementations[contract.entry]);
}

function contractFor(binding) {
    const contract = slots[binding.slot];
    if (
        !contract ||
        binding.module_id !== contract.id ||
        binding.contract_version !== contract.version ||
        Object.keys(binding.module_config).some(key => key !== "catalog_provider" || binding.slot === "context") ||
        (binding.module_config.catalog_provider !== undefined &&
            !catalogProviders.includes(binding.module_config.catalog_provider))
    )
        throw new Error("Invalid Pi export binding");
    return contract;
}

function handler(binding, contract, handle) {
    if (typeof handle !== "function") throw new Error("Missing Pi export handler " + contract.id);
    return {
        manifest: {
            slot: binding.slot,
            module_id: contract.id,
            contract_version: contract.version,
            composition: binding.slot === "hook" ? "ordered_many" : "select_one",
            module_features: [],
            config_schema: null,
        },
        invoke(method, params, invocation) {
            if (method !== contract.method) throw new Error("Unsupported Pi invocation " + method);
            return handle(params, {
                ...invocation,
                catalogProvider: binding.module_config.catalog_provider ?? defaultCatalog,
            });
        },
    };
}

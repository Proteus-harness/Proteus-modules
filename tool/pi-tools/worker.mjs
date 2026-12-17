#!/usr/bin/env node
import { runComponent } from "../../components/module-runtime-js/component.mjs";
// Validate the locked Pi distribution before the handshake for every slot.
import "./package-entry.mjs";

await runComponent(async binding => {
    if (binding.slot === "model") {
        const {modelExport} = await import("../../model/pi-provider/adapter.mjs");
        return modelExport(binding);
    }
    if (binding.slot === "tool") {
        const { createPiToolsExport } = await import("./adapter.mjs");
        return createPiToolsExport(binding);
    }
    const { loadJsonLineExport } = await import("../../workflow/pi-runtime/binding.mjs");
    const handler = await loadJsonLineExport(binding);
    if (binding.slot !== "hook" || binding.module_id !== "pi_compact") return handler;
    const { stockOutputOnlyContextHook } = await import("../../components/module-runtime-js/shared-context.mjs");
    return stockOutputOnlyContextHook(binding, handler);
});

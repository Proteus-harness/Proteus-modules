#!/usr/bin/env node
import { runComponent } from "../../components/module-runtime-js/component.mjs";
import { createPiToolsExport } from "./adapter.mjs";

await runComponent(async binding => {
    if (binding.slot === "model") {
        const {modelExport} = await import("../../model/pi-provider/adapter.mjs");
        return modelExport(binding);
    }
    if (binding.slot === "tool") return createPiToolsExport(binding);
    const { createJsonLineExport } = await import("../../workflow/pi-runtime/exports.mjs");
    const handler = createJsonLineExport(binding);
    if (binding.slot !== "hook") return handler;
    const { sharedContextHook } = await import("../../components/module-runtime-js/shared-context.mjs");
    return sharedContextHook(binding, handler);
});

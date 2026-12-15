// Fixed OpenCode exports only. Validate the exact identity we advertise;
// each handler still owns its configuration, methods and feature negotiation.
export function fixedManifest(binding, name, composition, invalid) {
    const contract = { ...name, contract_version: "v1", composition };
    for (const key of Object.keys(contract)) {
        if (binding[key] !== contract[key])
            throw new Error(invalid ?? `Expected ${name.slot}/${name.module_id} ${contract.contract_version} ${composition}`);
    }
    return { ...contract, module_features: [], config_schema: null };
}

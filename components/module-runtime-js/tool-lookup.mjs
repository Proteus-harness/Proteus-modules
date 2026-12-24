// Resolve the first exact match from a fixed selected tool inventory.
// Small built-in sets need no index; larger selected inventories reuse one.
export function toolLookup(tools) {
    if (tools.length <= 8) return name => tools.find(tool => tool.name === name);
    let byName;
    return name => {
        if (!byName) {
            byName = new Map();
            for (const tool of tools) {
                const key = tool.name;
                if (!byName.has(key)) byName.set(key, tool);
            }
        }
        return byName.get(name);
    };
}

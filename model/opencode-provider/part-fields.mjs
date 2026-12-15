// Only replay schema fields; never copy native text or tool input over canonical data.
const fields = {
    providerMetadata: 'both', metadata: 'read', cache: 'read', encrypted: 'read',
    namespace: 'both', providerExecuted: 'both',
};
const readable = Object.keys(fields);
const recorded = readable.filter(key => fields[key] === 'both');

function project(source, keys, result) {
    for (const key of keys)
        if (source[key] !== undefined) (result ??= {})[key] = source[key];
    return result;
}

export const historyFields = part => project(part, readable);
export const savedPart = block => project(block, recorded, { type: block.type });

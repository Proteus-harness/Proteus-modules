// The binding needs only the names. Do not load the sampling SDK for context.
export const defaultCatalog = "openai-codex";
export function catalogsByProvider(codex, go) {
    return { [defaultCatalog]: codex, "opencode-go": go };
}
export const catalogProviders = Object.freeze(Object.keys(catalogsByProvider()));

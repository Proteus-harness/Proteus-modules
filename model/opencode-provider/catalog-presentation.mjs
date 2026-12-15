// Catalog UI metadata only; not an SDK model resolver.
// Match Rust's catalog whitespace rule without trimming usable labels.
const hasNonWhitespace = /\P{White_Space}/u;

export function catalogEntry(model, effortModel = model) {
    const displayName = typeof model.name === 'string' && hasNonWhitespace.test(model.name)
        ? model.name : model.id;
    const id = model.id;
    const hidden = !model.enabled || model.status === 'deprecated';
    const { variants, settings } = effortModel;
    const efforts = variants.map(variant => variant.id);
    const requested = settings?.reasoningEffort;
    return { id, display_name: displayName, description: null, hidden,
        reasoning_efforts: efforts, default_reasoning_effort: efforts.includes(requested) ? requested : null };
}

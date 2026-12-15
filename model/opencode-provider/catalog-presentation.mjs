// Catalog UI metadata only; not an SDK model resolver.
export function reasoningFields({ variants, settings }) {
    const efforts = variants.map(variant => variant.id);
    const requested = settings?.reasoningEffort;
    return { reasoning_efforts: efforts,
        default_reasoning_effort: efforts.includes(requested) ? requested : null };
}

// Match Rust's catalog whitespace rule without trimming usable labels.
const hasNonWhitespace = /\P{White_Space}/u;

export function catalogEntry(model, { effortModel = model } = {}) {
    const displayName = typeof model.name === 'string' && hasNonWhitespace.test(model.name)
        ? model.name : model.id;
    return { id: model.id, display_name: displayName, description: null,
        hidden: !model.enabled || model.status === 'deprecated', ...reasoningFields(effortModel) };
}

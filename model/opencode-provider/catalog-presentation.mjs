// Catalog UI metadata only; not an SDK model resolver.
export function reasoningFields({ variants, settings }) {
    const efforts = variants.map(variant => variant.id);
    const requested = settings?.reasoningEffort;
    return { reasoning_efforts: efforts,
        default_reasoning_effort: efforts.includes(requested) ? requested : null };
}

export function catalogEntry(model) {
    return { id: model.id, display_name: model.name, description: null,
        hidden: !model.enabled || model.status === 'deprecated', ...reasoningFields(model) };
}

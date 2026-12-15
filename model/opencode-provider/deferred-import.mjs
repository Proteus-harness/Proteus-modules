// Cache successful imports only. A ready caller need not await a new Promise.
export function deferredImport(load, select) {
    let pending;
    const cell = {
        value: undefined,
        load: () => pending ??= load()
            .then(loaded => cell.value = select(loaded))
            .finally(() => { pending = undefined; }),
    };
    return cell;
}

// Share live reads by key; only the latest requested flight may populate the cache.
// Keep the await in the caller so cancellation and cache copies do not acquire an extra turn.
export function metadataReads(canceled, abandoned) {
    const live = new Map();
    let latest;
    const retire = (key, flight) => {
        if (live.get(key) === flight) live.delete(key);
        if (latest === flight) latest = undefined;
    };
    return (key, signal, start) => {
        let flight = live.get(key);
        if (!flight || flight.controller.signal.aborted) {
            const controller = new AbortController();
            flight = { controller, readers: 0, done: false, waiters: new Set() };
            live.set(key, flight);
            latest = flight;
            const promise = start(controller, () => latest === flight && !controller.signal.aborted)
                .finally(() => {
                    flight.done = true;
                    retire(key, flight);
                });
            // An unresolved Promise.race cannot unlink a canceled reader.
            // Attach once, and retain only subscribers that are still waiting.
            const finish = (ok, value) => {
                flight.outcome = { ok, value };
                for (const settle of flight.waiters) settle(ok, value);
            };
            promise.then(value => finish(true, value), error => finish(false, error));
        } else latest = flight;
        flight.readers++;
        let abort, settle;
        function detach() {
            if (settle) flight.waiters.delete(settle);
            if (abort) signal?.removeEventListener("abort", abort);
            settle = undefined;
            abort = undefined;
        }
        return {
            wait() {
                return new Promise((resolve, reject) => {
                    settle = (ok, value) => {
                        detach();
                        if (ok) resolve(value);
                        else reject(value);
                    };
                    const subscribed = settle;
                    abort = () => {
                        const reason = signal.reason ?? new Error(canceled);
                        // Match the previous Promise.race reaction ordering.
                        queueMicrotask(() => {
                            if (settle === subscribed) subscribed(false, reason);
                        });
                    };
                    if (flight.outcome) {
                        // Keep the already-settled promise first, as Promise.race did.
                        const current = settle;
                        queueMicrotask(() => current(flight.outcome.ok, flight.outcome.value));
                    } else {
                        flight.waiters.add(settle);
                        signal?.addEventListener("abort", abort, { once: true });
                        if (signal?.aborted) abort();
                    }
                });
            },
            release() {
                detach();
                if (--flight.readers === 0 && !flight.done) {
                    retire(key, flight);
                    flight.controller.abort(new Error(abandoned));
                }
            },
        };
    };
}

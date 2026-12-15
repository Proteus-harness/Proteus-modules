// One slot per metadata source; a superseded load still serves its own readers.
// Keep the await in the caller so cancellation and cache copies do not acquire an extra turn.
export function metadataReads(canceled, abandoned) {
    let pending;
    return (key, signal, start) => {
        if (!pending || pending.key !== key || pending.controller.signal.aborted) {
            const controller = new AbortController();
            const flight = { key, controller, readers: 0, done: false };
            pending = flight;
            flight.promise = start(controller, () => pending === flight && !controller.signal.aborted)
                .finally(() => {
                    flight.done = true;
                    if (pending === flight) pending = undefined;
                });
        }
        const flight = pending;
        flight.readers++;
        let abort;
        return {
            wait() {
                const stopped = new Promise((_, reject) => {
                    abort = () => reject(signal.reason ?? new Error(canceled));
                    signal?.addEventListener("abort", abort, { once: true });
                    if (signal?.aborted) abort();
                });
                return Promise.race([flight.promise, stopped]);
            },
            release() {
                if (abort) signal?.removeEventListener("abort", abort);
                if (--flight.readers === 0 && !flight.done) flight.controller.abort(new Error(abandoned));
            },
        };
    };
}

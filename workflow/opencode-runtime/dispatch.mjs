/** One native SessionStep invocation owns this scheduling state. */
export function toolBarrier(specs, signal) {
    let fence = Promise.resolve();
    const parallel = new Set();
    const queued = new Set();
    const cancelQueued = () => {
        for (const entry of queued) {
            // A running predecessor may not settle promptly. Its wait reaction
            // must no longer hold the cancelled operation or its payload.
            entry.start = undefined;
            entry.reject(signal.reason);
            entry.reject = undefined;
        }
        queued.clear();
    };
    function enqueue(before, entry) {
        if (!queued.size) signal.addEventListener("abort", cancelQueued, { once: true });
        queued.add(entry);
        before.then(() => {
            if (!queued.delete(entry)) return;
            if (!queued.size) signal.removeEventListener("abort", cancelQueued);
            entry.start();
        });
    }
    const schedule = (before, effect) => new Promise((resolve, reject) => enqueue(before, {
        start: () => {
            try { signal.throwIfAborted(); resolve(effect()); } catch (error) { reject(error); }
        },
        reject,
    }));
    const allowed = new Set(specs.filter(spec => spec.supports_parallel_tool_calls === true).map(spec => spec.name));
    return (call, effect) => {
        if (signal.aborted) return Promise.reject(signal.reason);
        if (allowed.has(call.name)) {
            const task = schedule(fence, effect);
            parallel.add(task);
            task.then(() => parallel.delete(task), () => parallel.delete(task));
            return task;
        }
        // Later fences already wait for this batch through the new fence.
        // Keep only parallel calls submitted after it in the pending set.
        // A fence waits only for settlement, not for the earlier results.
        // Promise.all would retain a finished large result until the last
        // tool settles, even after its original caller consumed it.
        const before = parallel.size ? new Promise(resolve => {
            let remaining = parallel.size + 1;
            const settled = () => { if (--remaining === 0) resolve(); };
            fence.then(settled, settled);
            for (const task of parallel) task.then(settled, settled);
        }) : fence;
        parallel.clear();
        const task = schedule(before, effect);
        // Later callers wait for settlement, not for this tool's output.
        // Drop successful values here as well as failures.
        const settled = () => {};
        fence = task.then(settled, settled);
        return task;
    };
}
